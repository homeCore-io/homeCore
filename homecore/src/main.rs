mod jwt_secret;
mod plugin_health_watch;
mod plugin_manager;

use anyhow::Result;
use hc_api::{
    group_store::{groups_path, GroupStore},
    logs::LogStreamState,
    rule_file_store::RuleFileStore,
    AppState,
};
use hc_auth::{hash_password, JwtService, Role, User};
use hc_broker::{Broker, BrokerConfig, ClientAcl};
use hc_config::{AppConfig, PluginEntry};
use hc_core::{device_naming, rule_loader, rule_resolver, Core, EventBus};
use hc_mqtt_client::{MqttClient, MqttClientConfig};
use hc_notify::NotificationService;
use hc_state::StateStore;
use ipnet::IpNet;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::RwLock;
use tracing::{error, info, warn};
use uuid::Uuid;

/// Wait for SIGTERM or SIGINT and return.
async fn wait_for_shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut term = signal(SignalKind::terminate()).expect("failed to register SIGTERM handler");
        let mut int = signal(SignalKind::interrupt()).expect("failed to register SIGINT handler");
        tokio::select! {
            _ = term.recv() => {
                info!(
                    "Stopping homeCore: it was asked to (SIGTERM, as Docker or systemd send). \
                     The API stops taking requests and every plugin is stopped"
                );
            }
            _ = int.recv() => {
                info!(
                    "Stopping homeCore: it was interrupted (SIGINT, Ctrl-C). The API stops \
                     taking requests and every plugin is stopped"
                );
            }
        }
    }
    #[cfg(not(unix))]
    {
        tokio::signal::ctrl_c()
            .await
            .expect("failed to listen for Ctrl-C");
        info!(
            "Stopping homeCore: it was interrupted (Ctrl-C). The API stops taking requests and \
             every plugin is stopped"
        );
    }
}

/// How long the saves at the very end may take (device state, last-heard
/// times, queued history) before [`exit_if_shutdown_overruns`] gives up on
/// them.
const FINAL_SAVES_WITHIN: Duration = Duration::from_secs(10);

/// After the first signal: a second one means "now". Whoever sends it has
/// stopped waiting, so homeCore exits at once instead of finishing the
/// orderly stop. Without this the second signal was swallowed — the handler
/// stays installed once tokio has taken a signal over — and the only way
/// left to end a stuck shutdown was SIGKILL.
async fn exit_on_second_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let (Ok(mut term), Ok(mut int)) = (
            signal(SignalKind::terminate()),
            signal(SignalKind::interrupt()),
        ) else {
            warn!(
                "Could not listen for a second SIGTERM or SIGINT while stopping; if the stop \
                 hangs it ends by its own time limit, or needs SIGKILL"
            );
            return;
        };
        let which = tokio::select! {
            _ = term.recv() => "SIGTERM",
            _ = int.recv() => "SIGINT",
        };
        error!(
            "homeCore was asked to stop a second time ({which}) before it had finished \
             stopping; exiting now without the rest of the orderly stop. Device changes from \
             the last second may not be saved, and a plugin may still be running: each stops \
             itself once homeCore is gone"
        );
        std::process::exit(1);
    }
    #[cfg(not(unix))]
    {
        if tokio::signal::ctrl_c().await.is_ok() {
            error!(
                "homeCore was interrupted a second time (Ctrl-C) before it had finished \
                 stopping; exiting now without the rest of the orderly stop"
            );
            std::process::exit(1);
        }
    }
}

/// The whole stop has a limit, however it was asked for (a signal, or a
/// restart from the API): the API's drain, the plugins, and the last saves
/// each have their own, and this is their sum. Past it something is waiting
/// on what will never come, and Docker or systemd would kill homeCore
/// anyway, without a word in the log about why.
async fn exit_if_shutdown_overruns(
    shutdown: tokio::sync::watch::Receiver<bool>,
    drain_timeout_secs: u64,
) {
    wait_for_shutdown_watch(shutdown).await;
    let limit = Duration::from_secs(drain_timeout_secs + 1)
        + plugin_manager::STOP_ALL_WITHIN
        + FINAL_SAVES_WITHIN;
    tokio::time::sleep(limit).await;
    error!(
        limit_secs = limit.as_secs(),
        "homeCore had still not stopped {} s after it began to: the API gets {} s, the plugins \
         {} s and the last saves {} s, and one of them is stuck. Exiting now. Device changes \
         from the last second may not be saved; the lines above say which step was reached",
        limit.as_secs(),
        drain_timeout_secs + 1,
        plugin_manager::STOP_ALL_WITHIN.as_secs(),
        FINAL_SAVES_WITHIN.as_secs(),
    );
    std::process::exit(1);
}

async fn wait_for_shutdown_watch(mut shutdown: tokio::sync::watch::Receiver<bool>) {
    loop {
        if shutdown.changed().await.is_err() {
            break;
        }
        if *shutdown.borrow() {
            break;
        }
    }
}

// ── base directory resolution ───────────────────────────────────────────────

/// Determine the homeCore installation directory.
///
/// Priority order (first match wins):
///   1. `--home <path>` command-line argument
///   2. `HOMECORE_HOME` environment variable
///   3. Current working directory of the process (default)
///
/// The intended deployment model is: install the package into a directory,
/// `cd` into it, and run the binary.  All data, config, and logs are then
/// visible siblings of the binary — no hidden directories, no user-home
/// scattered files.
fn resolve_base_dir() -> PathBuf {
    // 1. --home CLI arg
    let args: Vec<String> = std::env::args().collect();
    for i in 1..args.len() {
        if args[i] == "--home" {
            if let Some(p) = args.get(i + 1) {
                return PathBuf::from(p);
            }
        }
    }

    // 2. HOMECORE_HOME env var
    if let Ok(p) = std::env::var("HOMECORE_HOME") {
        if !p.is_empty() {
            return PathBuf::from(p);
        }
    }

    // 3. Current working directory
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

/// Determine the config file path.
///
/// Priority order:
///   1. `--config <path>` command-line argument
///   2. `HOMECORE_CONFIG` environment variable
///   3. `{base_dir}/config/homecore.toml`
fn resolve_config_path(base: &Path) -> PathBuf {
    let args: Vec<String> = std::env::args().collect();
    for i in 1..args.len() {
        if args[i] == "--config" {
            if let Some(p) = args.get(i + 1) {
                let path = PathBuf::from(p);
                return if path.is_relative() {
                    base.join(path)
                } else {
                    path
                };
            }
        }
    }
    if let Ok(p) = std::env::var("HOMECORE_CONFIG") {
        if !p.is_empty() {
            let path = PathBuf::from(p);
            return if path.is_relative() {
                base.join(path)
            } else {
                path
            };
        }
    }
    base.join("config").join("homecore.toml")
}

/// Phase 0 of plugin-config centralization: for each `(plugin_id, legacy_path)`,
/// import the plugin's existing config into the core-owned [`PluginConfigStore`]
/// (one-time byte-copy, idempotent — skipped if a central file already exists),
/// and return the **effective** config path to hand the plugin as `argv[1]`.
///
/// The effective path is the central file once it exists, otherwise the legacy
/// path verbatim — so a plugin with nothing to import behaves exactly as before.
/// `homecore.toml` is never rewritten; its `config` field stays the import source.
fn centralize_plugin_configs<'a>(
    store: &hc_api::PluginConfigStore,
    plugins: impl IntoIterator<Item = (&'a str, &'a str)>,
) -> std::collections::HashMap<String, String> {
    plugins
        .into_iter()
        .map(|(id, legacy_path)| {
            if !store.exists(id) {
                let legacy = Path::new(legacy_path);
                if legacy.exists() {
                    match store.import_legacy(id, legacy) {
                        Ok(true) => {
                            info!(
                                id,
                                "Copied {id}'s config from {legacy_path} into config/plugins \
                                 (once); {id} now reads it from there"
                            )
                        }
                        Ok(false) => {}
                        Err(e) => tracing::warn!(
                            id,
                            error = %e,
                            "Could not copy {id}'s config from {legacy_path} into config/plugins \
                             ({e}); {id} keeps reading it from {legacy_path}"
                        ),
                    }
                }
            }
            let effective = if store.exists(id) {
                store.path_for(id).to_string_lossy().into_owned()
            } else {
                legacy_path.to_string()
            };
            (id.to_string(), effective)
        })
        .collect()
}

// Stays here rather than moving to hc-config with the structs it operates
// on: it reads the managed-plugin store from hc-api, and hc-api is about to
// depend on hc-config to describe these same sections.
/// Merge the static `[[plugins]]` set with the managed-plugin store: drop
/// tombstoned (uninstalled) ids, then layer runtime-installed records on top
/// (records win on id collision). This is the effective set core spawns,
/// supervises, seeds registry records for, and hot-reload-watches.
fn build_effective_plugins(
    static_plugins: &[PluginEntry],
    managed: &hc_api::ManagedPluginStore,
    base: &Path,
) -> Vec<PluginEntry> {
    let removed = managed.removed_ids();
    let mut out: Vec<PluginEntry> = static_plugins
        .iter()
        .filter(|p| !removed.contains(&p.id))
        .cloned()
        .collect();
    for rec in managed.records() {
        if removed.contains(&rec.id) {
            continue;
        }
        out.retain(|p| p.id != rec.id);
        // Its settings are in its own folder once they are there, whatever
        // the record still says: the file's place is what homeCore goes by.
        let configs = hc_api::PluginConfigStore::for_home(base);
        let config = if configs.in_own_folder(&rec.id) {
            configs.path_for(&rec.id).to_string_lossy().into_owned()
        } else {
            rec.config
        };
        let mut entry = PluginEntry {
            id: rec.id,
            binary: rec.binary,
            config,
            enabled: rec.enabled,
            topics: rec.topics,
        };
        // Resolve any relative record paths against base_dir exactly as static
        // plugins are (absolute paths pass through), so activation doesn't depend
        // on the process's CWD.
        entry.resolve(base);
        out.push(entry);
    }
    out
}

// ── config structs ──────────────────────────────────────────────────────────
//
// Moved to the `hc-config` crate so `hc-api` can describe the same sections
// it already serves through GET/PUT /system/config. `main.rs` keeps parsing
// exactly the same shape.

// ── helpers ─────────────────────────────────────────────────────────────────

/// Default destination for the first-boot admin password file:
/// `<base_dir>/INITIAL_ADMIN_PASSWORD` — at the root of homeCore's home,
/// where it's the most discoverable. Operators bind-mounting the home
/// dir (appliance setup) see the file at the top of their host volume
/// rather than tucked inside `data/`.
fn default_admin_password_path(base_dir: &std::path::Path) -> std::path::PathBuf {
    base_dir.join("INITIAL_ADMIN_PASSWORD")
}

/// Parse `[auth] whitelist` into single-address entries.
///
/// Accepts a bare IP (`192.168.1.200`) or an explicit single-host prefix
/// (`192.168.1.200/32`, `::1/128`). **Ranges are refused.**
///
/// A whitelisted source gets synthetic Admin claims with no token at all, so a
/// range hands unauthenticated admin to every host inside it. `192.168.1.0/24`
/// reads like "my LAN" and means "254 devices may administer this house" — on a
/// home-automation VLAN that population is mostly IoT gear, the least
/// trustworthy set of hosts on the network.
///
/// Bad entries are skipped with a warning rather than failing startup, matching
/// how a malformed entry has always been treated: a typo should not take the
/// server down. Skipping is also the safe direction to fail here, since it
/// grants *less* access than intended rather than more.
///
/// Deliberately not applied to `[metrics] whitelist`, which gates a read-only
/// Prometheus endpoint and grants no admin — a range there is reasonable.
fn parse_auth_whitelist(entries: &[String]) -> Vec<IpNet> {
    entries
        .iter()
        .filter_map(|s| {
            let net = s
                .parse::<IpNet>()
                .or_else(|_| s.parse::<std::net::IpAddr>().map(IpNet::from))
                .map_err(|e| {
                    tracing::warn!(
                        entry = %s,
                        error = %e,
                        "Ignored {s:?} in [auth] whitelist: not an address or CIDR range ({e})"
                    )
                })
                .ok()?;

            if net.prefix_len() != net.max_prefix_len() {
                // Computed, not counted: `net.hosts()` is an iterator, so
                // counting it walks every address — 16M for a /8, worse for v6.
                let width = 1u128
                    .checked_shl((net.max_prefix_len() - net.prefix_len()) as u32)
                    .unwrap_or(u128::MAX);
                tracing::warn!(
                    entry = %s,
                    addresses = width,
                    "Ignored {s:?} in [auth] whitelist: it covers a range of {width} addresses. \
                     A whitelisted source gets Admin with no token, so this would grant \
                     unauthenticated admin to every host in it. List the addresses \
                     one by one instead (e.g. \"192.168.1.200\")."
                );
                return None;
            }
            Some(net)
        })
        .collect()
}

/// Write the auto-generated admin password to `path` with 0600 perms,
/// creating the parent directory if needed. Body is a small banner so
/// the file is self-explanatory if anyone opens it months later.
fn write_initial_admin_password(path: &std::path::Path, password: &str) -> std::io::Result<()> {
    use std::io::Write;

    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }

    let body = format!(
        "homeCore initial admin credentials\n\
         ---------------------------------\n\
         Username: admin\n\
         Password: {password}\n\
         \n\
         Generated automatically on first boot. Change the password\n\
         after your first login and DELETE THIS FILE.\n"
    );

    // Write with 0600 directly (open-with-mode) rather than write+chmod,
    // so the password is never on-disk world-readable for any window.
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(path)?;
        f.write_all(body.as_bytes())?;
        f.sync_all()?;
    }
    #[cfg(not(unix))]
    {
        let mut f = std::fs::File::create(path)?;
        f.write_all(body.as_bytes())?;
        f.sync_all()?;
    }
    Ok(())
}

/// Generate a random alphanumeric password of the given length.
///
/// This is the initial admin password, so it is drawn from the OS CSPRNG and
/// rejection-sampled — `% CHARSET.len()` on a 55-character set would skew the
/// first few characters, and a bias in an admin credential is not academic.
fn random_password(len: usize) -> String {
    const CHARSET: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZabcdefghjkmnpqrstuvwxyz23456789";
    // Largest multiple of the set size that fits in a byte; anything at or
    // above it is discarded rather than folded in.
    const LIMIT: u8 = u8::MAX - (u8::MAX % CHARSET.len() as u8);

    let mut out = String::with_capacity(len);
    let mut buf = [0u8; 64];
    while out.len() < len {
        getrandom::fill(&mut buf).expect("OS randomness unavailable");
        for &b in &buf {
            if b < LIMIT {
                out.push(CHARSET[(b % CHARSET.len() as u8) as usize] as char);
                if out.len() == len {
                    break;
                }
            }
        }
    }
    out
}

// ── main ────────────────────────────────────────────────────────────────────

#[tokio::main]
async fn main() -> Result<()> {
    // ── 1. Determine base directory and config file path ──────────────────
    //
    // This happens before any logging is initialised, so errors go to stderr.
    let base_dir = resolve_base_dir();
    let config_path = resolve_config_path(&base_dir);

    eprintln!("homeCore base directory: {}", base_dir.display());
    eprintln!("homeCore config file:    {}", config_path.display());

    // ── 2. Load config (path defaults filled in by resolve_paths below) ───
    let load_config = || -> AppConfig {
        let mut config: AppConfig = match std::fs::read_to_string(&config_path) {
            Ok(s) => match toml::from_str::<AppConfig>(&s) {
                Ok(c) => c,
                Err(e) => {
                    eprintln!(
                        "Warning: config parse error in {}: {e}; using defaults",
                        config_path.display()
                    );
                    AppConfig::default()
                }
            },
            Err(_) => AppConfig::default(),
        };
        // ── 3. Resolve all path fields relative to base_dir ───────────────
        config.resolve_paths(&base_dir);
        config
    };
    let mut config = load_config();

    // ── 3b. A staged restore (POST /system/restore) goes in place now, before
    // anything below opens the databases or reads the rules. If it brought a
    // homecore.toml, that is the config this start runs with.
    let staged_restore = {
        let central = hc_api::PluginConfigStore::for_home(&base_dir);
        let paths_by = |config: &AppConfig| hc_api::backup::BackupPaths {
            state_db_path: PathBuf::from(&config.storage.state_db_path),
            // Nothing has it open yet.
            state_db: None,
            history_db_path: PathBuf::from(&config.storage.history_db_path),
            with_history: true,
            config_path: config_path.clone(),
            config_dir: base_dir.join("config"),
            rules_dir: PathBuf::from(&config.rules.dir),
            plugin_configs: config
                .plugins
                .iter()
                .map(|p| hc_api::backup::PluginConfigEntry {
                    id: p.id.clone(),
                    path: if central.exists(&p.id) {
                        central.path_for(&p.id)
                    } else {
                        PathBuf::from(&p.config)
                    },
                })
                .collect(),
            plugins_store: Some(central.clone()),
            profiles_dir: Some(PathBuf::from(&config.profiles.dir)),
            calendars_dir: Some(PathBuf::from(&config.calendars.dir)),
            kept: None,
        };
        // Staged beside the state database of the config in use when it was
        // uploaded: this one.
        let staged_by = paths_by(&config);
        // Its files go where its own homecore.toml says, since that is the
        // config this start goes on with. They used to go where this one
        // says: a backup that keeps its databases or rules elsewhere was
        // restored to places the start then never looked in.
        let paths = match hc_api::backup::pending_config(&staged_by) {
            None => staged_by.clone(),
            Some(text) => match toml::from_str::<AppConfig>(&text) {
                Ok(mut restored) => {
                    restored.resolve_paths(&base_dir);
                    paths_by(&restored)
                }
                Err(e) => {
                    eprintln!(
                        "Warning: the homecore.toml in the staged restore does not parse ({e}); \
                         its files are put where the config in use says"
                    );
                    staged_by.clone()
                }
            },
        };
        match hc_api::backup::apply_pending_at(&paths, &staged_by.pending()) {
            None => None,
            Some(Ok(done)) => {
                eprintln!("Restored a staged backup: {done}");
                if done["restored"]
                    .as_array()
                    .is_some_and(|r| r.iter().any(|n| n == "config/homecore.toml"))
                {
                    config = load_config();
                }
                Some(Ok(done))
            }
            Some(Err(e)) => {
                eprintln!("Warning: the staged restore could not be applied: {e:#}");
                // Undoing a restore that an earlier start left unfinished may
                // have put the old homecore.toml back: this start read the
                // restored one above, and would go on with paths the file on
                // disk no longer names.
                config = load_config();
                Some(Err(format!("{e:#}")))
            }
        }
    };

    // ── 4. Create standard directory layout under base_dir ────────────────
    //
    // Harmless if directories already exist.  Failures are non-fatal so that
    // explicitly configured absolute paths elsewhere on the filesystem work.
    for subdir in &[
        "config/profiles",
        "config/calendars",
        "config/plugins",
        "data",
        "logs",
        "rules",
    ] {
        if let Err(e) = std::fs::create_dir_all(base_dir.join(subdir)) {
            eprintln!(
                "Warning: could not create {}/{subdir}: {e}",
                base_dir.display()
            );
        }
    }

    // ── 5. Initialise logging from config ──────────────────────────────────
    //
    // _logging_handle must remain in scope until the end of main() so the
    // background file-writer thread stays alive.
    // We also wire in a BroadcastLayer so the log-streaming WebSocket endpoint
    // can replay recent lines and subscribe to live log events.
    //
    // hc_time::init MUST run before init_with_broadcast — the very first log
    // line is formatted by the configured-tz timer, and OnceLock-set after
    // that point is silently lost. Parse failures fall through to the
    // default UTC (no panic) and emit a warning via eprintln! since logging
    // isn't up yet.
    if let Some(name) = config.location.timezone.as_deref() {
        match hc_time::parse_iana(name) {
            Ok(tz) => hc_time::init(tz),
            Err(e) => eprintln!(
                "[location].timezone unparseable ({e}); falling back to UTC for log/display formatting"
            ),
        }
    }
    // Who the broker knocks off because something else connected under
    // their id: read from its log, so the watcher is part of logging.
    let knocked_off = hc_broker::KnockedOff::new();
    // Who is connected to the broker and from where, also read from its log,
    // and the logins it refuses. Core's own client is never refused. The
    // deny list is kept beside the state database, so it outlives a restart.
    let deny_file = std::path::Path::new(&config.storage.state_db_path)
        .parent()
        .map(|d| d.join("broker_deny.json"))
        .unwrap_or_else(|| base_dir.join("data").join("broker_deny.json"));
    let broker_watch = hc_broker::BrokerWatch {
        deny: hc_broker::DenyList::protecting(["internal.core"]).kept_in(deny_file),
        ..Default::default()
    };
    // Warnings and errors, kept on disk so the evidence survives a restart
    // (`GET /logs?persisted=true`). Core's own through its tracing layer;
    // plugins' forwarded lines are appended below, once logging is up.
    let warn_log = match hc_logging::WarnFile::open(
        base_dir.join("logs"),
        hc_logging::warn_file::DEFAULT_MAX_BYTES,
    ) {
        Ok(w) => Some(w),
        Err(e) => {
            eprintln!("Warning: cannot keep warnings on disk: {e}");
            None
        }
    };
    let watchers: Vec<hc_logging::DynLayer> = vec![
        Box::new(knocked_off.layer()),
        Box::new(broker_watch.connections.layer()),
    ];
    let (_logging_handle, log_tx, log_ring, log_level_handle) =
        hc_logging::init_with_broadcast_and(
            &config.logging,
            config.logging.stream.ring_buffer_size,
            watchers,
            warn_log.as_ref(),
        )?;

    info!(
        base = %base_dir.display(),
        config = %config_path.display(),
        "Starting homeCore {} with settings from {} (data under {})",
        env!("CARGO_PKG_VERSION"),
        config_path.display(),
        base_dir.display()
    );

    // The household's temperature unit, for server-side text. °C if unset.
    if let Some(unit) = config.location.temperature_unit.as_deref() {
        match hc_types::temperature::TemperatureUnit::parse(unit) {
            Some(u) => hc_core::household::set_temperature_unit(Some(u)),
            None => warn!(
                unit,
                "Ignored [location] temperature_unit = {unit:?} in homecore.toml: it is not °C or \
                 °F, so °C is used. Set it to \"°C\" or \"°F\""
            ),
        }
    }

    // Log core's own SDK protocol version at startup. Plugins emit their
    // SDK version on heartbeat (component_versioning Phase B); state_bridge
    // compares incoming heartbeats against this `core_compat_version` and
    // warns on a mismatch. Single source of truth: hc-types::PROTOCOL_VERSION
    // (this crate is the wire-format authority — every event variant + topic
    // shape lives there). Don't substitute the binary's CARGO_PKG_VERSION;
    // it could drift independently from hc-types under per-component SemVer.
    info!(
        core_compat_version = hc_types::PROTOCOL_VERSION,
        "homeCore speaks plugin protocol version {}; plugins' heartbeats are checked against \
         it",
        hc_types::PROTOCOL_VERSION
    );

    // ── 6. MQTT broker: the embedded one, or `[broker] external_url` ───────
    let external_broker = config.broker.external().map_err(anyhow::Error::msg)?;
    // Logins core makes (runtimes, and plugins it installs or places) are
    // checked against core's own state, which is not open yet: the broker starts
    // first so core's client can connect. Until the list is filled in below,
    // only `[[broker.clients]]` can log in, which is all that connects that early.
    let live_logins: Arc<std::sync::OnceLock<hc_api::plugin_runtimes::BrokerLogins>> =
        Arc::new(std::sync::OnceLock::new());
    // What those logins may publish and subscribe to: set with them.
    let topic_gate: Arc<std::sync::OnceLock<hc_api::topic_access::TopicGate>> =
        Arc::new(std::sync::OnceLock::new());
    let broker_cfg = BrokerConfig {
        host: config.broker.host.clone(),
        port: config.broker.port,
        // 0 turns the v5 listener off — the form can't say "nothing" for a
        // field whose default is a port.
        v5_port: config.broker.v5_port.filter(|p| *p != 0),
        live_logins: Some(hc_broker::LiveLogins({
            let live = live_logins.clone();
            Arc::new(move |client_id, user, pass| {
                live.get()
                    .is_some_and(|l| l.accepts_as(client_id, user, pass))
            })
        })),
        topic_checks: Some(hc_broker::TopicChecks({
            let gate = topic_gate.clone();
            Arc::new(move |user, topic, access| {
                let use_ = match access {
                    hc_broker::Access::Publish => hc_api::topic_access::TopicUse::Publish,
                    hc_broker::Access::Subscribe => hc_api::topic_access::TopicUse::Subscribe,
                };
                // Before core's state is open no such login can connect.
                gate.get().is_some_and(|g| g.allows(user, topic, use_))
            })
        })),
        watch: broker_watch.clone(),
        tls_port: config.broker.tls_port,
        cert_path: config.broker.cert_path.clone(),
        key_path: config.broker.key_path.clone(),
        clients: config
            .broker
            .clients
            .iter()
            .map(|c| ClientAcl {
                client_id: c.id.clone(),
                password: c.password.clone(),
                allow_pub: c.allow_pub.clone(),
                allow_sub: c.allow_sub.clone(),
            })
            .collect(),
    };
    match &external_broker {
        Some((host, port)) => info!(
            host = %host,
            port,
            "Using the external MQTT broker at {host}:{port} set in [broker] external_url; \
             homeCore's own broker is not started"
        ),
        None => Broker::new(broker_cfg).spawn()?,
    }
    // Where core's own client, and a newly installed plugin, connect.
    let (mqtt_host, mqtt_port) = external_broker
        .clone()
        .unwrap_or_else(|| ("127.0.0.1".to_string(), config.broker.port));

    // ── 9. Internal MQTT client ────────────────────────────────────────────
    let internal_cred = config
        .broker
        .clients
        .iter()
        .find(|c| c.id == "internal.core")
        .cloned();
    let mqtt_cfg = MqttClientConfig {
        broker_host: mqtt_host.clone(),
        broker_port: mqtt_port,
        client_id: "internal.core".into(),
        username: internal_cred.as_ref().map(|c| c.id.clone()),
        password: internal_cred.as_ref().map(|c| c.password.clone()),
    };
    let (mut mqtt_client, mut mqtt_rx) = MqttClient::new(mqtt_cfg.clone());
    let publish_handle = mqtt_client.publish_handle();
    // The plugin supervisors don't count time core is off its broker as a
    // plugin's silence.
    plugin_manager::follow_core_link(publish_handle.link());

    // Set up a ready signal so plugins are launched only after the internal
    // MQTT client has subscribed to homecore/#.  This prevents registration
    // messages from being published before anyone is listening.
    let (ready_tx, ready_rx) = tokio::sync::oneshot::channel::<()>();
    mqtt_client.set_ready_notify(ready_tx);

    // ── 10. State store ─────────────────────────────────────────────────────
    let store = StateStore::open(
        &config.storage.state_db_path,
        &config.storage.history_db_path,
    )
    .await?;

    // The staged restore, applied before the store opened, goes in the audit
    // now there is one to write to.
    let just_restored = matches!(staged_restore, Some(Ok(_)));
    if let Some(outcome) = staged_restore {
        let mut e = hc_state::AuditEntry::success(
            hc_state::AuditActorType::System,
            None,
            "system",
            "system.restore_completed",
        );
        e.target_kind = Some("system".into());
        e.target_id = Some("backup".into());
        match outcome {
            Ok(done) => {
                info!(
                    %done,
                    "Started from a restored backup: the restore staged before this start was \
                     put in place ({done})"
                );
                e.detail = done;
            }
            Err(err) => {
                tracing::error!(
                    error = %err,
                    "The restore staged before this start was not applied: {err}. homeCore starts \
                     with the data it has; a staged archive, if one was still waiting, was set \
                     aside as {} so it is not tried again at every start. Fix the cause and \
                     restore the backup again",
                    hc_api::backup::FAILED
                );
                e.result = hc_state::AuditResult::Error;
                e.detail = serde_json::json!({ "error": err });
            }
        }
        if let Err(err) = store.record_audit(&e).await {
            tracing::warn!(
                error = %err,
                "Could not write the audit record of the restore applied at this start: {err}. \
                 The restore itself is not affected"
            );
        }
    }

    match device_naming::backfill_missing_canonical_names(&store).await {
        Ok(0) => {}
        Ok(count) => info!(
            count,
            "Gave {count} devices that had none a unique canonical name"
        ),
        Err(e) => tracing::warn!(
            error = %e,
            "Could not give devices without a canonical name one at start ({e}); those left \
             have none until it is tried again at the next start"
        ),
    }

    // Rooms get a record, a name and a stable id — once, and before any plugin
    // registers: a registration that found no record first would make the
    // room afresh. See `hc_core::rooms`.
    match hc_core::rooms::migrate(&store).await {
        Ok(done) if done == hc_core::rooms::Migrated::default() => {}
        Ok(done) => info!(
            named = done.named,
            recorded = done.recorded,
            "Rooms: gave {} rooms a name and recorded {} with a stable id (once, before any \
             plugin registers)",
            done.named,
            done.recorded
        ),
        Err(e) => tracing::warn!(
            error = %e,
            "Could not give rooms their records and stable ids at start ({e}); it is tried \
             again at the next start"
        ),
    }

    // ── 11. Event buses ─────────────────────────────────────────────────────
    // internal_bus: carries only Event::MqttMessage (raw MQTT traffic).
    //   Subscribers: state_bridge, timer_manager, glue, mode_manager, engine.
    // pub_bus: carries all typed events (DeviceStateChanged, RuleFired, etc.).
    //   Subscribers: engine, hc-api (event log, WS stream, plugin registry).
    // Sized for bursts: a subscriber that falls further behind than this
    // loses the oldest messages ("lagged"). The state bridge takes a few
    // thousand reports a second, so 8,192 rides out a burst several times the
    // size of a house's start-up; a few MB of memory.
    let internal_bus = EventBus::new(8192);
    let pub_bus = EventBus::new(4096);
    // With an external broker, core keeps its own logins there (Mosquitto's
    // dynamic security): see `hc_api::mosquitto_logins`.
    let mosquitto_logins = external_broker.is_some().then(|| {
        hc_api::mosquitto_logins::MosquittoLogins::start(publish_handle.clone(), &internal_bus)
    });

    // Devices and scenes added, edited or removed — by anything — are
    // announced from the store, so no edit path can forget to.
    // A device added, or one whose name or other details changed, is also
    // the moment to look again at automations held off for naming a device
    // homeCore did not know (`rule_resolver::spawn_recompile_held`, below).
    let devices_changed = Arc::new(tokio::sync::Notify::new());
    {
        let bus = pub_bus.clone();
        let devices_changed = Arc::clone(&devices_changed);
        store.on_change(move |event| {
            if matches!(
                event,
                hc_types::event::Event::DeviceAdded { .. }
                    | hc_types::event::Event::DeviceMetadataChanged { .. }
            ) {
                devices_changed.notify_one();
            }
            let _ = bus.publish(event);
        });
    }

    // Shared plugin registry — populated by config seeding and PluginManager,
    // consumed by AppState and API handlers.
    let plugin_registry: Arc<RwLock<HashMap<String, hc_api::PluginRecord>>> =
        Arc::new(RwLock::new(HashMap::new()));
    // Per-plugin command channels for start/stop/restart from API handlers.
    let plugin_commands: hc_api::PluginCommandChannels = Arc::new(RwLock::new(HashMap::new()));

    // Subscribe the plugin-registry listener early — BEFORE plugins spawn.
    // Plugins publish their retained capability manifest on CONNACK during
    // startup; spawning this inside AppState::new_with_plugins is too late
    // because broadcast channels don't replay history on late subscribe.
    hc_api::spawn_plugin_registry_listener(pub_bus.clone(), plugin_registry.clone());

    // The management channel, made here rather than with AppState so the
    // listener below can use it for the manifests plugins publish at startup.
    // Replies come back on their own private channel, never the public bus:
    // a `get_config` reply is a plugin's whole config, secrets included.
    let management_responses = hc_core::ManagementResponses::default();
    let management_rpc =
        hc_api::management_rpc::ManagementRpc::new(publish_handle.clone(), &management_responses);

    // A plugin whose manifest asks for `api_scopes` gets an API key from core,
    // sent to it over the management channel. Same timing as the registry
    // listener: before plugins spawn.
    hc_api::plugin_access::spawn_plugin_api_access(
        pub_bus.clone(),
        store.clone(),
        plugin_registry.clone(),
        hc_api::plugin_access::local_api_base(&config.server.host, config.server.port),
        hc_api::plugin_access::deliver_over(management_rpc.clone()),
        {
            // Plugins in homecore.toml and `[[broker.clients]]` are known from
            // the start; installs and runtimes once the store is open.
            let known: Vec<String> = config
                .plugins
                .iter()
                .map(|p| p.id.clone())
                .chain(config.broker.clients.iter().map(|c| c.id.clone()))
                .collect();
            let live = live_logins.clone();
            Arc::new(move |id: &str| {
                known.iter().any(|k| k == id) || live.get().is_some_and(|l| l.is_installed(id))
            })
        },
    );

    // Persist plugin learned-state writes (homecore/plugins/<id>/state/set) to
    // redb and re-publish the merged doc as the retained authoritative state.
    // Subscribes to the raw MQTT bus (internal_bus carries Event::MqttMessage).
    hc_api::spawn_plugin_state_listener(
        internal_bus.clone(),
        store.clone(),
        publish_handle.clone(),
    );

    // ── 12. Load rules from TOML files ────────────────────────────────────
    let rules_dir = PathBuf::from(&config.rules.dir);
    let rules = {
        let dir = rules_dir.clone();
        tokio::task::spawn_blocking(move || rule_loader::load_all(&dir)).await??
    };

    let rules = if rules.is_empty() {
        // Migration: if the rules directory is empty but redb has rules, write
        // each out to a TOML file so the new file-based system picks them up.
        let legacy = store.list_rules().await.unwrap_or_default();
        if !legacy.is_empty() {
            info!(
                count = legacy.len(),
                dir = %rules_dir.display(),
                "The rules directory {} is empty but the state database has {} rules; writing \
                 them out to files there (once)",
                rules_dir.display(),
                legacy.len()
            );
            let fs = RuleFileStore::new(&rules_dir);
            for rule in &legacy {
                if let Err(e) = fs.write_rule(rule) {
                    tracing::warn!(
                        rule_id = %rule.id,
                        error = %e,
                        "Could not write rule {:?} ({}) out to {} ({e}); it is not loaded from \
                         a file",
                        rule.name,
                        rule.id,
                        rules_dir.display()
                    );
                }
            }
            // Reload from files so the migrated set is canonical.
            let dir = rules_dir.clone();
            match tokio::task::spawn_blocking(move || rule_loader::load_all(&dir)).await? {
                Ok(migrated) => {
                    info!(
                        count = migrated.len(),
                        "Moved the rules to files in {} and loaded {} of them from there",
                        rules_dir.display(),
                        migrated.len()
                    );
                    migrated
                }
                Err(e) => {
                    tracing::warn!(
                        error = %format!("{e:#}"),
                        "Wrote the rules out to {} but could not load them back ({e:#}); \
                         running the {} rules from the state database this time",
                        rules_dir.display(),
                        legacy.len()
                    );
                    legacy
                }
            }
        } else {
            info!(
                "No rules in {} or the state database; starting with none",
                rules_dir.display()
            );
            vec![]
        }
    } else {
        info!(
            count = rules.len(),
            dir = %rules_dir.display(),
            "Loaded {} rules from {}",
            rules.len(),
            rules_dir.display()
        );
        rules
    };

    let source_rules_handle = Arc::new(hc_core::RuleSet::new(rules.clone()));
    let rules = rule_resolver::compile_rules_for_store(&store, rules).await?;

    let modes_path = base_dir.join("config").join("modes.toml");
    let glue_path = base_dir.join("config").join("glue.toml");

    // ── Graceful shutdown channel ──────────────────────────────────────────
    //
    // `shutdown_tx` is used by the signal handler task AND the API's
    // POST /system/restart handler to broadcast a shutdown to the rule
    // engine, scheduler, HTTP server, and other long-running tasks.
    // Each subsystem holds a cloned receiver.
    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);

    // Spawn a task that waits for SIGTERM/SIGINT and then sends the shutdown signal.
    let shutdown_tx_signal = shutdown_tx.clone();
    tokio::spawn(async move {
        wait_for_shutdown_signal().await;
        let _ = shutdown_tx_signal.send(true);
        exit_on_second_signal().await;
    });
    tokio::spawn(exit_if_shutdown_overruns(
        shutdown_rx.clone(),
        config.shutdown.drain_timeout_secs,
    ));

    let calendar_dir = PathBuf::from(&config.calendars.dir);
    let calendar_expansion_days = config.calendars.expansion_days;

    // Live battery watcher config — held by AppState so REST handlers can
    // read (and one day patch) it; the receiver is read by the watcher.
    let battery_initial = hc_core::battery_watcher::BatteryConfig {
        threshold_pct: config.battery.threshold_pct,
        recover_band_pct: config.battery.recover_band_pct,
        notify_channel: config.battery.notify_channel.clone(),
        notify_on_recovered: config.battery.notify_on_recovered,
    };
    let (battery_tx, battery_rx) = tokio::sync::watch::channel(battery_initial);
    let battery_tx = Arc::new(battery_tx);

    // Alerts (H4): the engine runs inside core; the API serves what it keeps.
    let alerts = hc_core::alerts::AlertsHandle::new();
    // Automations a removed device turned off are alerts until fixed.
    alerts.watch_automations(Arc::clone(&source_rules_handle));
    plugin_health_watch::spawn(
        knocked_off.clone(),
        alerts.clone(),
        plugin_commands.clone(),
        plugin_registry.clone(),
        store.clone(),
        shutdown_rx.clone(),
    );
    plugin_health_watch::spawn_silence(
        store.clone(),
        internal_bus.clone(),
        alerts.clone(),
        config
            .alerts
            .plugin_silent_after_mins
            .filter(|m| *m > 0)
            .map_or(hc_core::plugin_silence::SILENT_AFTER, |m| {
                chrono::Duration::minutes(i64::from(m))
            }),
        shutdown_rx.clone(),
    );
    // Temperatures converted to °C as they arrive; the vocabulary check reports them.
    let unit_conversions = hc_core::unit_ingest::Conversions::default();

    let mut core = Core::new(
        internal_bus.clone(),
        pub_bus.clone(),
        store.clone(),
        Some(publish_handle.clone()),
    )
    .with_location(config.location.latitude, config.location.longitude)
    .with_modes(modes_path.clone())
    .with_glue(glue_path)
    .with_startup_delay(config.startup.plugin_ready_delay_secs)
    .with_drain_timeout(config.shutdown.drain_timeout_secs)
    .with_catchup_window(config.scheduler.catchup_window_minutes)
    .with_alerts_sent_file(
        std::path::Path::new(&config.storage.state_db_path).with_file_name("alerts.sent"),
    )
    .with_scheduler_alive_file(
        std::path::Path::new(&config.storage.state_db_path).with_file_name("scheduler.alive"),
    )
    .with_rules_dir(rules_dir.clone())
    .with_calendar_dir(calendar_dir.clone())
    .with_calendar_expansion_days(calendar_expansion_days)
    .with_shutdown(shutdown_rx.clone())
    .with_log_stream(log_tx.clone(), log_ring.clone())
    .with_plugin_log_sink({
        // Plugins' warnings are kept on disk beside core's own (core's go
        // through the warn file's tracing layer). Taken where the bridge
        // receives them, so core's own lines that name a plugin aren't
        // mistaken for a plugin's and kept twice.
        let w = warn_log.clone();
        std::sync::Arc::new(move |line: &hc_types::LogLine| {
            if let Some(w) = &w {
                if hc_logging::warn_file::is_warn_or_above(&line.level) {
                    w.append(line);
                }
            }
        })
    })
    .with_battery_config(battery_rx)
    .with_alerts(alerts.clone())
    .with_unit_conversions(unit_conversions.clone())
    .with_management_responses(management_responses.clone())
    .with_alert_channel(config.alerts.notify_channel.clone());

    // Ecosystem profiles: the folder of profiles, the device type catalog and
    // transforms, which the app can change while homeCore runs. Core hears
    // every topic on the broker, so that a profile turned on later takes its
    // devices in, and so the app can show what the broker carries that no
    // profile takes in.
    let profile_set = hc_core::profiles::ProfileSet::load(&config.profiles.dir);
    // Logins for devices that connect to the broker themselves, beside the
    // profiles: the broker checks them live, the app makes them.
    let device_logins = Arc::new(hc_api::mqtt_logins::DeviceLogins::new(&config.profiles.dir));
    mqtt_client.add_subscription("#");
    // The broker's answers about the logins core keeps there (`#` does not
    // reach `$` topics).
    if external_broker.is_some() {
        mqtt_client.add_subscription(hc_api::mosquitto_logins::RESPONSE_TOPIC);
    }
    core = core.with_profiles(Arc::clone(&profile_set));

    // ── 13. MQTT forwarder → internal bus ──────────────────────────────────
    // Only MqttMessage events flow through here; typed events go to pub_bus.
    {
        let bus_clone = internal_bus.clone();
        tokio::spawn(async move {
            loop {
                match mqtt_rx.recv().await {
                    Ok(event) => {
                        let _ = bus_clone.publish(event);
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                        tracing::warn!(
                            missed = n,
                            "MQTT forwarder: fell behind and dropped {n} MQTT messages before they \
                             reached homeCore's event bus; device reports and plugin messages \
                             among them were not handled"
                        );
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        });
    }

    // ── 13b. Notification service + Core.start BEFORE MQTT client runs ─────
    //
    // State_bridge subscribes to internal_bus inside Core::start. It must be
    // live before the MQTT client begins receiving retained messages on
    // `homecore/#`, otherwise those early deliveries (plugin capability
    // manifests in particular) are broadcast to zero subscribers and lost.
    // tokio::broadcast does not buffer for future subscribers.
    // Held so the API layer gets the same instance the rule executor uses.
    let mut notify_service: Option<std::sync::Arc<NotificationService>> = None;
    if !config.notify.channels.is_empty() {
        let count = config.notify.channels.len();
        let svc = std::sync::Arc::new(NotificationService::from_configs(config.notify.channels)?);
        info!(
            channels = count,
            registered = svc.channel_names().len(),
            "Notifications ready: {} of the {count} channels in [notify] were set up",
            svc.channel_names().len()
        );
        notify_service = Some(svc.clone());
        core = core.with_notify(svc);
    }

    let hub_vars = core.hub_vars_handle();
    let pauses = core.pauses_handle();
    // Filled once the management channel exists, below: Notify steps' pictures.
    let plugin_files = core.plugin_files_slot();
    let (rules_handle, fire_history, calendar_handle, purge_fn) = core.start(rules).await?;

    // ── 14. MQTT event loop ────────────────────────────────────────────────
    tokio::spawn(async move {
        if let Err(e) = mqtt_client.run().await {
            tracing::error!(
                error = %e,
                "homeCore's MQTT client stopped: {e}. It reconnects to the broker by itself, so \
                 this is a bug; please report it. homeCore no longer hears plugins or devices \
                 until it is restarted"
            );
        }
    });

    // ── Managed-plugin store (Phase A) ────────────────────────────────────
    // The effective plugin set = static [[plugins]] minus uninstalled
    // (tombstoned) ids, plus runtime-installed managed records (records win on
    // id collision). Reassigning `config.plugins` routes every downstream use —
    // config centralization, record seeding, spawn, hot-reload watcher — through
    // it with no other change. Uninstall tombstones an id in this store so it
    // stays removed across restarts even while still declared in homecore.toml.
    let managed_plugins = std::sync::Arc::new(hc_api::ManagedPluginStore::load(
        base_dir.join("config").join("plugins"),
    ));
    {
        let removed = managed_plugins.removed_ids();
        if !removed.is_empty() {
            info!(
                ?removed,
                "Not starting uninstalled plugins {removed:?}, though homecore.toml may still \
                 list them"
            );
        }
    }
    // TRANSITION(third-party-plugins): see `hc_api::plugin_layout` for what
    // to remove with this block.
    // Each installed plugin keeps its settings, files and logs in its own
    // folder (`plugins/<id>/data`). A house from before that has them in the
    // shared `config/plugins` and `config/logs`: move them now, before any
    // plugin starts and before anything watches those folders. One that
    // cannot be moved keeps running on its old files and says so.
    let plugin_home = base_dir.canonicalize().unwrap_or_else(|_| base_dir.clone());
    let plugin_layout = hc_api::plugin_layout::Layout::of_home(&plugin_home);
    // The containment choices are kept in two files; settle them once, and
    // say which plugins stay contained against what the list says.
    managed_plugins.reconcile_containment();
    let plugins_not_moved: Vec<(String, hc_types::PluginNotice)> = {
        // Plugins declared by hand keep their files where they are, and an
        // installed plugin's move must not take theirs.
        let by_hand: Vec<hc_api::plugin_layout::Who> = config
            .plugins
            .iter()
            .filter(|p| managed_plugins.record(&p.id).is_none())
            .map(|p| hc_api::plugin_layout::Who::by_hand(&p.id, &p.binary))
            .collect();
        // A backup first, so the house as it was can be put back. Without
        // the history: the move leaves it alone, and copying it takes
        // minutes on a large house.
        let kept_dir = {
            let d = PathBuf::from(&config.backup.dir);
            if d.is_absolute() {
                d
            } else {
                base_dir.join(d)
            }
        };
        let configs = hc_api::PluginConfigStore::for_home(&base_dir);
        let backup_paths = hc_api::backup::BackupPaths {
            state_db_path: PathBuf::from(&config.storage.state_db_path),
            state_db: Some(store.state_db()),
            history_db_path: PathBuf::from(&config.storage.history_db_path),
            with_history: false,
            config_path: config_path.clone(),
            config_dir: base_dir.join("config"),
            rules_dir: PathBuf::from(&config.rules.dir),
            plugin_configs: config
                .plugins
                .iter()
                .map(|p| hc_api::backup::PluginConfigEntry {
                    id: p.id.clone(),
                    path: if configs.exists(&p.id) {
                        configs.path_for(&p.id)
                    } else {
                        PathBuf::from(&p.config)
                    },
                })
                .collect(),
            plugins_store: Some(configs),
            profiles_dir: Some(PathBuf::from(&config.profiles.dir)),
            calendars_dir: Some(PathBuf::from(&config.calendars.dir)),
            kept: None,
        };
        let make_backup = |file: &std::path::Path| -> Result<u64, String> {
            std::fs::create_dir_all(&kept_dir)
                .map_err(|e| format!("could not make {} ({e})", kept_dir.display()))?;
            hc_api::backup::write_backup_file(&backup_paths, file).map_err(|e| format!("{e:#}"))
        };
        hc_api::plugin_layout::migrate_at_start(
            &plugin_layout,
            &managed_plugins,
            hc_api::plugin_layout::AtStart {
                by_hand: &by_hand,
                backup_file: kept_dir.join(format!(
                    "homecore-backup-before-plugin-folders-{}.zip",
                    chrono::Utc::now().format("%Y%m%dT%H%M%SZ")
                )),
                make_backup: &make_backup,
                just_restored,
            },
        )
        .notices()
    };

    // Every installed plugin can log in to the broker: one whose config has
    // no password (written before installs minted one) is given its own now,
    // before it starts. Unnoticed while the broker was anonymous; refused the
    // moment it asks for logins.
    for rec in managed_plugins.records() {
        let path = std::path::Path::new(&rec.config);
        let path = if path.is_absolute() {
            path.to_path_buf()
        } else {
            base_dir.join(path)
        };
        // In its own folder when it is there, whatever the record says.
        let configs = hc_api::PluginConfigStore::for_home(&plugin_home);
        let path = if configs.in_own_folder(&rec.id) {
            configs.path_for(&rec.id)
        } else {
            path
        };
        match hc_api::plugin_config_store::ensure_broker_password(&path) {
            Ok(true) => {
                info!(
                    plugin_id = %rec.id,
                    "Gave {} a broker password in {}: its config had none, and the broker \
                     would refuse it without one",
                    rec.id,
                    path.display()
                )
            }
            Ok(false) => {}
            Err(e) => {
                warn!(
                    plugin_id = %rec.id,
                    error = %format!("{e:#}"),
                    "Could not check that {}'s config {} has a broker password ({e:#}); if it \
                     has none, the broker refuses it. Check the file",
                    rec.id,
                    path.display()
                )
            }
        }
    }
    // Branches declared in homecore.toml for plugins that aren't installed
    // packages; an installed one's record says its branches, live.
    let listed_topics: Vec<(String, Vec<String>)> = {
        let removed = managed_plugins.removed_ids();
        let records = managed_plugins.records();
        config
            .plugins
            .iter()
            .filter(|p| !p.topics.is_empty())
            .filter(|p| !removed.contains(&p.id) && !records.iter().any(|r| r.id == p.id))
            .map(|p| (p.id.clone(), p.topics.clone()))
            .collect()
    };
    config.plugins = build_effective_plugins(&config.plugins, &managed_plugins, &base_dir);

    // Absolute install root, so an installed plugin's recorded binary/config
    // paths work regardless of the process CWD (dynamic spawn + next boot).
    let install_base = base_dir.canonicalize().unwrap_or_else(|_| base_dir.clone());
    let _ = live_logins.set(hc_api::plugin_runtimes::BrokerLogins {
        listed_topics: listed_topics.clone(),
        runtimes: store.plugin_runtimes(),
        devices: Some(Arc::clone(&device_logins)),
        config_plugins_dir: install_base.join("config").join("plugins"),
        plugins_dir: Some(install_base.join("plugins")),
        // An installed plugin's config is looked up as it is needed, in its
        // own folder: only those listed in homecore.toml are fixed here.
        listed: config
            .plugins
            .iter()
            .filter(|p| managed_plugins.record(&p.id).is_none())
            .map(|p| {
                let path = std::path::PathBuf::from(&p.config);
                let path = if path.is_absolute() {
                    path
                } else {
                    base_dir.join(path)
                };
                (p.id.clone(), path)
            })
            .collect(),
    });
    if let Some(logins) = live_logins.get() {
        let _ = topic_gate.set(hc_api::topic_access::TopicGate::new(
            logins.clone(),
            Some(pub_bus.clone()),
        ));
        // Keep the gate's lookups (files, runtimes, logins) off the broker's
        // thread, which routes every message: refresh them here instead.
        let gate = topic_gate.clone();
        tokio::spawn(async move {
            let mut every = tokio::time::interval(hc_api::topic_access::REFRESH_EVERY);
            every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                every.tick().await;
                let gate = gate.clone();
                let done = tokio::task::spawn_blocking(move || {
                    if let Some(g) = gate.get() {
                        g.refresh_now();
                    }
                })
                .await;
                if let Err(e) = done {
                    // The broker falls back to refreshing on its own thread.
                    warn!(
                        error = %e,
                        "Refreshing what each broker login may use failed ({e}); the broker \
                         refreshes it on its own thread when it next checks a login"
                    );
                }
            }
        });
    }
    if let (Some(m), Some(logins)) = (&mosquitto_logins, live_logins.get()) {
        let (m, logins) = (Arc::clone(m), logins.clone());
        tokio::spawn(async move { m.take_over(logins).await });
    }
    // A device login takes no name a configured client or a plugin logs in with.
    {
        let fixed: Vec<String> = config.broker.clients.iter().map(|c| c.id.clone()).collect();
        let live = live_logins.clone();
        device_logins.set_taken(move |name| {
            fixed.iter().any(|f| f == name)
                || live.get().is_some_and(|l| l.is_reserved_client_id(name))
        });
    }
    // Channel: the install handler pushes a freshly-installed plugin here and a
    // listener (below) spawns it into the running supervisor — no restart.
    let (plugin_spawn_tx, mut plugin_spawn_rx) =
        tokio::sync::mpsc::channel::<hc_api::InstalledPlugin>(8);

    // ── 15. Launch plugins (after MQTT is subscribed) ─────────────────────
    //
    // Wait for the internal MQTT client to confirm its homecore/# subscription
    // before spawning plugins.  This ensures that registration messages
    // published by plugins on startup are not missed due to a race condition.
    {
        // Asked to stop before the broker ever answered: stop. This wait used to
        // be the one place a SIGTERM could not reach, so a homeCore whose broker
        // was unreachable could only be killed.
        let mut ready_rx = ready_rx;
        let waiting = shutdown_rx.clone();
        let mut said = false;
        loop {
            tokio::select! {
                _ = &mut ready_rx => break,
                _ = wait_for_shutdown_watch(waiting.clone()) => {
                    info!(
                        "Stopping homeCore as asked, before the MQTT broker at \
                         {mqtt_host}:{mqtt_port} ever answered; no plugins were started"
                    );
                    return Ok(());
                }
                _ = tokio::time::sleep(std::time::Duration::from_secs(30)), if !said => {
                    tracing::error!(
                        broker = %format!("{mqtt_host}:{mqtt_port}"),
                        "The MQTT broker hasn't answered in 30 seconds. Plugins start once it does; \
                         until then nothing reaches homeCore."
                    );
                    said = true;
                }
            }
        }

        // Publish the configured TZ as a retained MQTT message so plugin
        // SDKs can pick it up on connect and apply it to their tracing
        // subscriber. Plugin tracing init runs before broker connect, so
        // the very first log lines render in UTC; the SDK's subscription
        // to this topic delivers the retained payload within a few ms of
        // connect and `hc_time::init` swaps the formatter zone in place.
        // No catch-up logic needed — `RwLock<Tz>` updates are seen by the
        // next log event automatically.
        let tz_name = hc_time::configured_tz().to_string();
        if let Err(e) = publish_handle
            .publish_retained("homecore/system/tz", tz_name.clone().into_bytes())
            .await
        {
            tracing::warn!(
                error = %e,
                "Could not publish the time zone {tz_name} to homecore/system/tz ({e}); plugins \
                 log in UTC until homeCore next starts"
            );
        } else {
            tracing::debug!(tz = %tz_name, "Published retained homecore/system/tz");
        }

        // The house's coordinates, beside the zone, for plugins that need to
        // know where the house is (weather for "home"). The same `[location]`
        // sunrise and sunset come from.
        let here = hc_types::location::HouseLocation {
            latitude: config.location.latitude,
            longitude: config.location.longitude,
        };
        if let Err(e) = publish_handle
            .publish_retained(hc_types::location::TOPIC, here.to_payload())
            .await
        {
            tracing::warn!(
                error = %e,
                "Could not publish the house's location to {} ({e}); plugins that need it \
                 (weather for \"home\") don't have it until homeCore next starts",
                hc_types::location::TOPIC
            );
        }

        // Restore each plugin's durable learned-state as a retained MQTT message
        // so a (re)connecting plugin loads it on subscribe. The broker's retained
        // store is in-memory (lost on restart); redb is the durable source.
        match store.plugin_state_list_ids().await {
            Ok(ids) => {
                for id in ids {
                    if let Ok(Some(doc)) = store.plugin_state_get(&id).await {
                        let bytes = serde_json::to_vec(&doc).unwrap_or_default();
                        let topic = format!("homecore/plugins/{id}/state");
                        if let Err(e) = publish_handle.publish_retained(&topic, bytes).await {
                            tracing::warn!(
                                plugin_id = %id,
                                error = %e,
                                "Could not publish {id}'s saved learned state to {topic} ({e}); \
                                 {id} starts without it this time"
                            );
                        }
                    }
                }
            }
            Err(e) => tracing::warn!(
                error = %e,
                "Could not list the plugins' saved learned state at start ({e}); plugins start \
                 without it this time"
            ),
        }

        // ── Plugin config centralization (Phase 0) ──────────────────────────
        // Move each plugin's config to a core-owned central location
        // (`{base}/config/plugins/<id>.toml`) so a fetch+uncompress upgrade of a
        // plugin can't clobber it, and the API/editor/file-edit all target one
        // file. The import is a one-time byte-copy (preserves comments +
        // secrets); homecore.toml is NOT rewritten — its `config` field stays as
        // the import source. A plugin with nothing to import falls back to its
        // legacy path verbatim, so this is a no-op for anything unexpected.
        let plugin_config_store = hc_api::PluginConfigStore::for_home(&base_dir);
        let plugin_config_paths = centralize_plugin_configs(
            &plugin_config_store,
            config
                .plugins
                .iter()
                .map(|p| (p.id.as_str(), p.config.as_str())),
        );
        let effective_config = |p: &PluginEntry| {
            plugin_config_paths
                .get(&p.id)
                .cloned()
                .unwrap_or_else(|| p.config.clone())
        };

        // Seed plugin records for ALL configured plugins (enabled and disabled)
        // so the API can list them before registration messages arrive.
        {
            let mut map = plugin_registry.write().await;
            for p in &config.plugins {
                map.entry(p.id.clone())
                    .or_insert_with(|| hc_api::PluginRecord {
                        plugin_id: p.id.clone(),
                        registered_at: chrono::Utc::now(),
                        status: if p.enabled {
                            "starting".into()
                        } else {
                            "stopped".into()
                        },
                        enabled: p.enabled,
                        managed: true,
                        config_path: Some(effective_config(p)),
                        binary_path: Some(p.binary.clone()),
                        last_heartbeat: None,
                        last_restart: None,
                        restart_count: 0,
                        uptime_started: None,
                        device_count: 0,
                        log_level: hc_api::configured_log_level(effective_config(p)),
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
                        asks: hc_api::PluginAsks::default(),
                    });
            }
            // Stamp installed_version from what core keeps on disk — the
            // install record, or the version folder the binary was installed
            // into — for every configured plugin, running or not: a stopped
            // or disabled one never says its own version, and the UI needs
            // it to say what's installed and whether an update is available.
            // A plugin configured by hand outside an install folder stays None.
            for p in &config.plugins {
                if let Some(pr) = map.get_mut(&p.id) {
                    if let Some(v) = managed_plugins.installed_version(&p.id, &p.binary) {
                        pr.installed_version = Some(v);
                    }
                    // Whether it runs contained, and what its package asks
                    // for: an installed package's record says. A plugin
                    // listed in homecore.toml by hand runs as it always has.
                    if let Some(rec) = managed_plugins.record(&p.id) {
                        pr.contain_as(&rec);
                    }
                    // One whose files could not be moved into its own folder
                    // at this start says so on its page.
                    if let Some((_, notice)) = plugins_not_moved.iter().find(|(id, _)| *id == p.id)
                    {
                        pr.notices.push(notice.clone());
                    }
                }
            }
        }

        if config.plugins.is_empty() {
            info!("No plugins to start: none are installed or listed in homecore.toml");
        } else {
            let total = config.plugins.len();
            let enabled = config.plugins.iter().filter(|p| p.enabled).count();
            info!(
                total,
                enabled,
                "Starting plugins: {enabled} of {total} are turned on; the rest stay stopped"
            );
            let processes: Vec<_> = config
                .plugins
                .iter()
                .map(|p| plugin_manager::PluginProcess {
                    id: p.id.clone(),
                    binary: PathBuf::from(&p.binary),
                    config: PathBuf::from(effective_config(p)),
                    enabled: p.enabled,
                    data_dir: hc_api::plugin_install::plugin_data_dir(
                        &install_base.join("plugins"),
                        &p.id,
                    ),
                    probe: hc_sandbox::probe,
                })
                .collect();
            plugin_manager::spawn_all(
                processes,
                plugin_registry.clone(),
                plugin_commands.clone(),
                pub_bus.clone(),
                shutdown_rx.clone(),
            )
            .await;
        }
    };

    // Activate freshly-installed plugins without a restart: convert each install
    // request to a supervised process. Lives for the whole run.
    {
        let plugins = plugin_registry.clone();
        let cmds = plugin_commands.clone();
        let bus = pub_bus.clone();
        let sd = shutdown_rx.clone();
        let plugins_dir = install_base.join("plugins");
        tokio::spawn(async move {
            while let Some(req) = plugin_spawn_rx.recv().await {
                info!(
                    plugin_id = %req.id,
                    "{} was just installed; starting it without a restart",
                    req.id
                );
                plugin_manager::spawn_one(
                    plugin_manager::PluginProcess {
                        data_dir: hc_api::plugin_install::plugin_data_dir(&plugins_dir, &req.id),
                        id: req.id,
                        binary: PathBuf::from(req.binary),
                        config: PathBuf::from(req.config),
                        enabled: req.enabled,
                        probe: hc_sandbox::probe,
                    },
                    plugins.clone(),
                    cmds.clone(),
                    bus.clone(),
                    sd.clone(),
                )
                .await;
            }
        });
    }

    // ── 16. Notification service + core.start moved up to 13b so the state
    //        bridge subscribes to internal_bus before the MQTT client begins
    //        delivering retained manifest messages.

    // ── Hot-reload watcher for rule TOML files ─────────────────────────────
    // Must be kept alive for the duration of the process.
    let _rule_watcher = hc_core::rule_loader::RuleWatcher::start(
        rules_dir.clone(),
        store.clone(),
        std::sync::Arc::clone(&source_rules_handle),
        std::sync::Arc::clone(&rules_handle),
        Some(purge_fn.clone()),
    )?;
    rule_resolver::spawn_recompile_held(
        devices_changed,
        store.clone(),
        std::sync::Arc::clone(&source_rules_handle),
        std::sync::Arc::clone(&rules_handle),
        Some(purge_fn),
    );

    // Hot-reload plugin config: an operator editing config/plugins/<id>.toml (or
    // an API PUT) restarts that plugin so it re-reads its config. Bound at
    // function scope so the watcher lives for the whole run.
    let _plugin_config_watcher = hc_api::PluginConfigWatcher::start(
        hc_api::PluginConfigStore::for_home(&base_dir),
        plugin_commands.clone(),
        config.plugins.iter().map(|p| p.id.clone()).collect(),
    )?;

    // ── 17. JWT service ────────────────────────────────────────────────────
    let jwt_secret_path = config.auth.jwt_secret_file.clone().unwrap_or_else(|| {
        jwt_secret::default_secret_path(std::path::Path::new(&config.storage.state_db_path))
    });
    let jwt_secret_bytes =
        jwt_secret::load_or_create(config.auth.jwt_secret.as_deref(), &jwt_secret_path)?;
    let jwt = JwtService::new_hs256(&jwt_secret_bytes, config.auth.token_expiry_hours);

    // ── 18. Bootstrap default admin account ───────────────────────────────
    let count = store.user_count().await?;
    if count == 0 {
        let password = random_password(16);
        let hash = tokio::task::spawn_blocking({
            let p = password.clone();
            move || hash_password(&p)
        })
        .await??;

        let admin = User {
            id: Uuid::new_v4(),
            username: "admin".to_string(),
            password_hash: hash,
            role: Role::Admin,
            created_at: chrono::Utc::now(),
            token_version: 0,
            pin_hash: None,
        };
        store.create_user(&admin).await?;

        // Resolve where to drop the password file. Empty path opts out
        // entirely; default sits at base_dir/INITIAL_ADMIN_PASSWORD.
        // Relative overrides resolve against base_dir, matching the
        // pattern used by storage / rules / profiles / logging paths.
        let pw_file_path: Option<std::path::PathBuf> =
            match config.auth.initial_admin_password_file.as_ref() {
                Some(p) if p.as_os_str().is_empty() => None,
                Some(p) if p.is_absolute() => Some(p.clone()),
                Some(p) => Some(base_dir.join(p)),
                None => Some(default_admin_password_path(&base_dir)),
            };

        if let Some(ref path) = pw_file_path {
            if let Err(e) = write_initial_admin_password(path, &password) {
                tracing::warn!(
                    path = %path.display(),
                    error = %e,
                    "Could not write the first admin password to {} ({e}); it is only in the \
                     banner below",
                    path.display()
                );
            } else {
                tracing::info!(
                    path = %path.display(),
                    "Wrote the first admin password to {}; delete the file after signing in",
                    path.display()
                );
            }
        }

        tracing::warn!("━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━");
        tracing::warn!("  Default admin account created.");
        tracing::warn!("  Username : admin");
        tracing::warn!("  Password : {password}");
        if let Some(ref path) = pw_file_path {
            tracing::warn!("  Saved to : {}", path.display());
        }
        tracing::warn!("  Change this password immediately after first login!");
        tracing::warn!("━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━");
    }

    // ── 19. REST + WebSocket API ───────────────────────────────────────────

    let whitelist = parse_auth_whitelist(&config.auth.whitelist);

    if !whitelist.is_empty() {
        info!(
            count = whitelist.len(),
            entries = %whitelist.iter().map(|n| n.to_string()).collect::<Vec<_>>().join(", "),
            "[auth] whitelist: requests from {} get in as Admin with no token",
            whitelist.iter().map(|n| n.to_string()).collect::<Vec<_>>().join(", ")
        );
    }

    // Whose X-Forwarded-For the sign-in limit reads its caller from. It
    // grants nothing, so ranges are fine here.
    let trusted_proxies = hc_api::rate_limit::parse_trusted_proxies(&config.auth.trusted_proxies);
    if !trusted_proxies.is_empty() {
        info!(
            count = trusted_proxies.len(),
            entries = %trusted_proxies.iter().map(|n| n.to_string()).collect::<Vec<_>>().join(", "),
            "[auth] trusted_proxies: sign-in tries through {} are counted per caller, by the \
             address each reports in X-Forwarded-For",
            trusted_proxies.iter().map(|n| n.to_string()).collect::<Vec<_>>().join(", ")
        );
    }

    // Parse the separate metrics whitelist — same lenient parser as the auth
    // whitelist (CIDR or bare IP). Empty list means /metrics is unreachable.
    let metrics_whitelist: Vec<IpNet> = config
        .metrics
        .whitelist
        .iter()
        .filter_map(|s| {
            s.parse::<IpNet>()
                .or_else(|_| s.parse::<std::net::IpAddr>().map(IpNet::from))
                .map_err(|e| {
                    tracing::warn!(
                        entry = %s,
                        error = %e,
                        "Ignored {s:?} in [metrics] whitelist: not an address or CIDR range ({e})"
                    )
                })
                .ok()
        })
        .collect();

    if metrics_whitelist.is_empty() {
        info!(
            "/api/v1/metrics is closed to every caller: [metrics] whitelist is not set. \
             This is the default and is deliberate: the endpoint is opened explicitly, never \
             auto-discovered from the host's network. To allow a scraper, set e.g. \
             `[metrics] whitelist = [\"10.0.0.5/32\"]` in homecore.toml and restart."
        );
    } else {
        info!(
            count = metrics_whitelist.len(),
            entries = %metrics_whitelist.iter().map(|n| n.to_string()).collect::<Vec<_>>().join(", "),
            "[metrics] whitelist: only {} may read /api/v1/metrics",
            metrics_whitelist.iter().map(|n| n.to_string()).collect::<Vec<_>>().join(", ")
        );
    }

    let rule_file_store = RuleFileStore::new(&rules_dir);
    // Rules follow a device out however it goes: removed in the app, by its
    // plugin, or with its mode.
    rule_file_store.follow_removals(&pub_bus, store.clone());

    let group_store = GroupStore::new(groups_path(&rules_dir));
    let groups = group_store.load().unwrap_or_else(|e| {
        tracing::warn!(
            error = %e,
            "Could not load the automation groups from {} ({e}); starting with none. The next \
             change to a group overwrites that file, so fix it first",
            groups_path(&rules_dir).display()
        );
        Vec::new()
    });

    // Back up the authoritative (central) config file for each plugin, falling
    // back to the legacy path for anything not migrated. Migration ran during
    // plugin startup above, so central files already exist by now.
    let backup_config_store = hc_api::PluginConfigStore::for_home(&base_dir);
    let plugin_configs: Vec<hc_api::backup::PluginConfigEntry> = config
        .plugins
        .iter()
        .map(|p| hc_api::backup::PluginConfigEntry {
            id: p.id.clone(),
            path: if backup_config_store.exists(&p.id) {
                backup_config_store.path_for(&p.id)
            } else {
                std::path::PathBuf::from(&p.config)
            },
        })
        .collect();
    let backup_paths = hc_api::backup::BackupPaths {
        state_db_path: std::path::PathBuf::from(&config.storage.state_db_path),
        state_db: Some(store.state_db()),
        history_db_path: std::path::PathBuf::from(&config.storage.history_db_path),
        with_history: true,
        config_path: config_path.clone(),
        config_dir: base_dir.join("config"),
        rules_dir: rules_dir.clone(),
        plugin_configs,
        plugins_store: Some(backup_config_store.clone()),
        profiles_dir: Some(std::path::PathBuf::from(&config.profiles.dir)),
        calendars_dir: Some(calendar_dir.clone()),
        kept: Some(hc_api::backup::KeptBackups {
            dir: {
                let d = std::path::PathBuf::from(&config.backup.dir);
                if d.is_absolute() {
                    d
                } else {
                    base_dir.join(d)
                }
            },
            every_hours: config.backup.every_hours,
            keep: config.backup.keep,
        }),
    };

    // InfluxDB v2 metrics exporter (opt-in). Subscribes to pub_bus so it
    // sees the same DeviceStateChanged events the rule engine + WebSocket
    // clients see. Errors during writes are logged and dropped — never
    // block the bus.
    if config.influx.enabled {
        hc_influx::spawn(config.influx.clone(), pub_bus.subscribe());
    }

    let store_for_pictures = store.clone();
    let app_state = AppState::new(hc_api::AppStateParams {
        raw_bus: Some(internal_bus.clone()),
        publish: Some(publish_handle),
        source_rules_handle: Some(source_rules_handle),
        rules_handle: Some(rules_handle),
        rule_file_store: Some(rule_file_store),
        whitelist,
        modes_path: Some(modes_path),
        plugins: plugin_registry.clone(),
        ..hc_api::AppStateParams::new(store, pub_bus, jwt)
    });

    let app_state = if config.logging.stream.enabled {
        app_state.with_log_stream(LogStreamState {
            tx: log_tx,
            ring: log_ring,
        })
    } else {
        app_state
    }
    .with_backup_paths(backup_paths)
    .with_profiles(Arc::clone(&profile_set))
    .with_mqtt_logins(Arc::clone(&device_logins))
    .with_mosquitto_logins(mosquitto_logins.clone())
    .with_fire_history(fire_history)
    .with_hub_vars(hub_vars)
    .with_pauses(pauses)
    .with_group_store(group_store, groups)
    .with_battery_config(battery_tx)
    .with_alerts(alerts)
    .with_broker_if(external_broker.is_none(), broker_watch, knocked_off.clone())
    .with_warn_log(warn_log)
    .with_unit_conversions(unit_conversions)
    .with_homecore_config_path(config_path.clone())
    .with_history_retention_days(config.storage.history_retention_days)
    // Inject the binary crate's CARGO_PKG_VERSION so /health,
    // /system/status, and /system/versions all report the homecore
    // version, not hc-api's. Without this override, AppState defaults
    // to hc-api's version — which caused the v0.1.4 hotfix
    // (operator-visible v0.1.2 inside a v0.1.3 image because hc-api
    // was at 0.1.2). See HEALTH-VERSION-SOURCE-1.
    .with_homecore_version(env!("CARGO_PKG_VERSION"))
    .with_shutdown_tx(shutdown_tx.clone());

    let app_state = if let Some(cal) = calendar_handle {
        app_state.with_calendar(cal, calendar_dir, calendar_expansion_days)
    } else {
        app_state
    }
    .with_plugin_commands(plugin_commands)
    .with_managed_plugins(managed_plugins.clone())
    .with_plugin_install(std::sync::Arc::new(hc_api::InstallContext {
        plugins_dir: install_base.join("plugins"),
        config_plugins_dir: install_base.join("config").join("plugins"),
        broker_host: if external_broker.is_some() {
            mqtt_host.clone()
        } else {
            config.broker.host.clone()
        },
        broker_port: mqtt_port,
        listed_topics,
    }))
    .with_plugin_runtimes(config.plugin_runtimes.clone())
    .with_mqtt_takeover(mqtt_cfg.clone())
    .with_plugin_spawn(plugin_spawn_tx)
    .with_reference_memory(
        std::path::Path::new(&config.storage.state_db_path)
            .with_file_name("plugin_device_references.json"),
    )
    .with_management_rpc({
        let rpc = management_rpc;
        let _ = plugin_files.set(std::sync::Arc::new(hc_api::PluginFilesRpc {
            rpc: rpc.clone(),
            store: store_for_pictures,
        }));
        rpc
    })
    .with_log_level_handle(log_level_handle)
    .with_uds_allowed_uids(hc_api::admin_uds::resolve_allowed_uids(
        &config.auth.admin_uds.allowed_uids,
    ))
    .with_refresh_token_expiry_days(config.auth.refresh_token_expiry_days)
    .with_metrics_whitelist(metrics_whitelist)
    .with_trusted_proxies(trusted_proxies);
    // Which plugins name other plugins' devices, kept as they say so.
    hc_api::plugin_references::spawn_remembering(app_state.clone());

    // The same notification service the rule executor holds, so a send-test
    // exercises the channel that actually delivers.
    let app_state = match notify_service {
        Some(svc) => app_state.with_notify(svc),
        None => app_state,
    };

    // Enable the plugin registry when `[registry]` has both a url and a pubkey.
    let app_state = match (&config.registry.url, &config.registry.public_key) {
        (Some(url), Some(pk)) if !url.trim().is_empty() && !pk.trim().is_empty() => {
            info!(
                url = %url,
                "Plugin registry on: plugins are offered from {url}, checked against [registry] \
                 public_key"
            );
            app_state.with_registry(std::sync::Arc::new(hc_api::registry::RegistryClient::new(
                url.clone(),
                pk.clone(),
            )))
        }
        _ => app_state,
    };

    // The other plugin sources: the ones an admin added, and homecore.toml's.
    let app_state = match app_state.plugin_install.clone() {
        Some(install) => {
            let declared: Vec<hc_api::sources::DeclaredSource> = config
                .sources
                .iter()
                .map(|st| hc_api::sources::DeclaredSource {
                    url: st.url.clone(),
                    name: st.name.clone(),
                    public_key: st.public_key.clone(),
                    enabled: st.enabled,
                })
                .collect();
            let policy = hc_api::sources::Policy::from_env();
            if policy.loopback_http() {
                warn!(
                    "{} is set, so a plugin source may be plain http on 127.0.0.1 (and nowhere \
                     else). That is for trying a source being built on this machine; unset it \
                     and restart homeCore for a house people live in",
                    hc_api::sources::TRIAL_HTTP_ENV
                );
            }
            let sources = std::sync::Arc::new(hc_api::sources::Sources::open_with(
                &install.config_plugins_dir,
                &declared,
                policy,
            ));
            let ids = sources.ids();
            if !ids.is_empty() {
                info!(
                    sources = ?ids,
                    "Plugin sources beside homeCore's own: {}. Their plugins are listed in the                      Catalog as not reviewed by homeCore, each checked against its source's                      pinned key",
                    ids.join(", ")
                );
            }
            app_state.with_sources(sources)
        }
        None => app_state,
    };
    hc_api::sources::spawn_refresher(app_state.clone());

    // Sessions ended before a restart stay ended.
    app_state.load_ended_sessions().await;
    hc_api::backup::spawn_schedule(app_state.clone());
    hc_api::host_stats::spawn_sampler();

    // Reconcile plugin status: plugins that registered before the AppState
    // subscriber was active will still show "starting".  Check device store
    // for evidence of registration and promote to "active".
    {
        let reg = app_state.plugins.clone();
        let store = app_state.store.clone();
        tokio::spawn(async move {
            // Small delay to let any in-flight registrations settle.
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            if let Ok(devices) = store.list_devices().await {
                let active_plugins: std::collections::HashSet<String> =
                    devices.iter().map(|d| d.plugin_id.clone()).collect();
                let mut map = reg.write().await;
                for rec in map.values_mut() {
                    if rec.status == "starting" && active_plugins.contains(&rec.plugin_id) {
                        rec.status = "active".into();
                    }
                }
            }
        });
    }

    let api_host = config.server.host.clone();
    let api_port = config.server.port;
    let drain_timeout_secs = config.shutdown.drain_timeout_secs;
    let api_shutdown_rx = shutdown_rx.clone();

    // Resolve web_admin dist_path relative to base_dir.
    let web_admin_dist_path = if config.web_admin.enabled {
        config.web_admin.dist_path.as_ref().map(|p| {
            let path = std::path::Path::new(p);
            if path.is_absolute() {
                path.to_path_buf()
            } else {
                base_dir.join(p)
            }
        })
    } else {
        None
    };

    // Admin UDS listener (optional). If misconfigured at parse time (e.g.
    // unparseable mode), log and skip — don't fail startup.
    let admin_uds_cfg = if config.auth.admin_uds.enabled {
        match u32::from_str_radix(
            config
                .auth
                .admin_uds
                .mode
                .trim_start_matches("0o")
                .trim_start_matches('0'),
            8,
        ) {
            Ok(mode) => Some(hc_api::AdminUdsConfig {
                path: std::path::PathBuf::from(&config.auth.admin_uds.path),
                group: config.auth.admin_uds.group.clone(),
                mode,
            }),
            Err(e) => {
                tracing::warn!(
                    mode = %config.auth.admin_uds.mode,
                    error = %e,
                    "Not opening the admin socket: [auth.admin_uds] mode {:?} is not an octal \
                     mode like \"0660\" ({e}). Fix it and restart",
                    config.auth.admin_uds.mode
                );
                None
            }
        }
    } else {
        None
    };

    // Periodic prune of used/revoked refresh tokens. Keeps the store from
    // growing unbounded over long uptimes. Fires every hour; cheap.
    {
        let store = app_state.store.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(std::time::Duration::from_secs(3600));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tick.tick().await;
                match store.prune_refresh_tokens().await {
                    Ok(0) => {}
                    Ok(n) => tracing::debug!(pruned = n, "refresh tokens pruned"),
                    Err(e) => tracing::warn!(
                        error = %e,
                        "Could not prune used and revoked refresh tokens ({e}); trying again in \
                         an hour"
                    ),
                }
            }
        });
    }

    // Periodic prune of the audit log to honour the retention window.
    // Fires every 6 hours.
    {
        let store = app_state.store.clone();
        let retention_days = config.auth.audit_retention_days as i64;
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(std::time::Duration::from_secs(6 * 3600));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tick.tick().await;
                let cutoff = chrono::Utc::now() - chrono::Duration::days(retention_days);
                match store.prune_audit_before(cutoff).await {
                    Ok(0) => {}
                    Ok(n) => tracing::info!(
                        pruned = n,
                        "Pruned {n} audit records older than {retention_days} days ([auth] \
                         audit_retention_days)"
                    ),
                    Err(e) => tracing::warn!(
                        error = %e,
                        "Could not prune audit records older than {retention_days} days ({e}); \
                         trying again in 6 hours"
                    ),
                }
            }
        });
    }

    // Device state history retention: prune at startup, then hourly.
    // `[storage] history_retention_days`, read here once; 0 keeps everything.
    {
        let store = app_state.store.clone();
        let retention_days = config.storage.history_retention_days;
        if retention_days > 0 {
            tokio::spawn(async move {
                let mut tick = tokio::time::interval(std::time::Duration::from_secs(3600));
                tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                loop {
                    tick.tick().await;
                    let Some(cutoff) =
                        hc_state::history::history_cutoff(chrono::Utc::now(), retention_days)
                    else {
                        continue;
                    };
                    match store.prune_history_before(cutoff).await {
                        Ok(0) => {}
                        Ok(n) => {
                            tracing::info!(
                                pruned = n,
                                retention_days,
                                "Pruned {n} device history records older than {retention_days} \
                                 days ([storage] history_retention_days)"
                            )
                        }
                        Err(e) => tracing::warn!(
                            error = %e,
                            "Could not prune device history older than {retention_days} days \
                             ({e}); trying again in an hour"
                        ),
                    }
                }
            });
        }
    }

    // Reports that changed nothing but when a device was last heard are kept
    // in memory and written here, all in one commit, rather than one sync to
    // disk each. Once more at shutdown.
    let seen_store = app_state.store.clone();
    {
        let store = seen_store.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(60));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tick.tick().await;
                if let Err(e) = store.flush_seen().await {
                    warn!(
                        error = %e,
                        "Could not save when devices were last heard ({e}); kept in memory and \
                         tried again in a minute"
                    );
                }
            }
        });
    }
    // Device state that changed only in memory (most reports), written each
    // second in one commit instead of one synced commit per report.
    {
        let store = seen_store.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(1));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tick.tick().await;
                if let Err(e) = store.flush_devices().await {
                    warn!(
                        error = %e,
                        "Could not save changed device state ({e}); kept in memory and tried \
                         again in a second"
                    );
                }
            }
        });
    }

    let restart_flag = app_state.restart_requested.clone();
    let mut api_task = tokio::spawn(async move {
        hc_api::serve(
            &api_host,
            api_port,
            app_state,
            api_shutdown_rx,
            drain_timeout_secs,
            web_admin_dist_path,
            admin_uds_cfg,
        )
        .await
    });
    let restart_requested = restart_flag;
    let shutdown_wait = wait_for_shutdown_watch(shutdown_rx.clone());
    tokio::pin!(shutdown_wait);

    let mut shutdown_requested = false;
    let api_result: anyhow::Result<()> = tokio::select! {
        result = &mut api_task => result.unwrap_or_else(|join| Err(join.into())),
        _ = &mut shutdown_wait => {
            shutdown_requested = true;
            match tokio::time::timeout(
                Duration::from_secs(drain_timeout_secs + 1),
                &mut api_task,
            )
            .await
            {
                Ok(result) => result.unwrap_or_else(|join| Err(join.into())),
                Err(_) => {
                    warn!(
                        drain_timeout_secs,
                        "Stopping homeCore: the API server had not stopped {} s after being \
                         asked; cutting it off",
                        drain_timeout_secs + 1
                    );
                    api_task.abort();
                    let _ = api_task.await;
                    Ok(())
                }
            }
        }
    };

    if shutdown_requested && api_result.is_ok() {
        // Each plugin's supervisor began stopping it when shutdown was
        // signalled; exiting before they finish leaves plugins running.
        info!(
            "Stopping homeCore: the API server has stopped; waiting up to {} s for the plugins \
             to stop",
            plugin_manager::STOP_ALL_WITHIN.as_secs()
        );
        if !plugin_manager::wait_for_supervisors(plugin_manager::STOP_ALL_WITHIN).await {
            warn!(
                "Not every plugin had stopped within {} s when homeCore exited; check for \
                 leftover plugin processes (each also stops itself once homeCore is gone)",
                plugin_manager::STOP_ALL_WITHIN.as_secs()
            );
        }
    }
    // Saved however the API stopped: device state changed in the last second
    // and "last heard" times live only in memory until flushed.
    if shutdown_requested {
        info!(
            "Stopping homeCore: saving device state, last-heard times and queued history \
             (up to {} s)",
            FINAL_SAVES_WITHIN.as_secs()
        );
    }
    if let Err(e) = seen_store.flush_devices().await {
        warn!(
            error = %e,
            "Could not save device state on the way out ({e}); changes from the last second \
             are lost"
        );
    }
    if let Err(e) = seen_store.flush_seen().await {
        warn!(
            error = %e,
            "Could not save when devices were last heard on the way out ({e}); the times since \
             the last save (up to a minute) are lost"
        );
    }
    // And the state history still queued for its writer.
    seen_store.flush_history().await;
    api_result?;

    if shutdown_requested {
        if restart_requested.load(std::sync::atomic::Ordering::SeqCst) {
            // A clean 0 here leaves homeCore stopped under systemd's
            // Restart=on-failure; ask the supervisor to start it again.
            info!(
                code = hc_api::RESTART_EXIT_CODE,
                "homeCore has stopped; exiting with code {} so that systemd or Docker starts \
                 it again, as asked",
                hc_api::RESTART_EXIT_CODE
            );
            std::process::exit(hc_api::RESTART_EXIT_CODE);
        }
        info!("homeCore has stopped, as asked");
        std::process::exit(0);
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auth_whitelist_accepts_single_addresses_in_either_notation() {
        let got = parse_auth_whitelist(&[
            "192.168.1.200".into(),
            "192.168.1.201/32".into(),
            "::1".into(),
            "fe80::1/128".into(),
        ]);
        let rendered: Vec<String> = got.iter().map(|n| n.to_string()).collect();
        assert_eq!(
            rendered,
            vec![
                "192.168.1.200/32",
                "192.168.1.201/32",
                "::1/128",
                "fe80::1/128"
            ]
        );
    }

    #[test]
    fn auth_whitelist_refuses_ranges() {
        // A range like 192.168.1.0/24 would grant tokenless admin to every
        // host on the network. That must not parse.
        let got = parse_auth_whitelist(&[
            "192.168.1.0/24".into(),
            "10.0.0.0/8".into(),
            "0.0.0.0/0".into(),
            "2001:db8::/32".into(),
        ]);
        assert!(got.is_empty(), "ranges must be refused, got: {got:?}");
    }

    #[test]
    fn auth_whitelist_skips_bad_entries_without_dropping_good_ones() {
        // One typo should not cost the operator the entries either side of it,
        // and should not take startup down.
        let got = parse_auth_whitelist(&[
            "192.168.1.200".into(),
            "not-an-ip".into(),
            "192.168.1.0/24".into(),
            "192.168.1.201".into(),
        ]);
        let rendered: Vec<String> = got.iter().map(|n| n.to_string()).collect();
        assert_eq!(rendered, vec!["192.168.1.200/32", "192.168.1.201/32"]);
    }

    #[test]
    fn auth_whitelist_empty_stays_empty() {
        // Empty means "no bypass at all" — it must never widen to a default.
        assert!(parse_auth_whitelist(&[]).is_empty());
    }

    #[test]
    fn centralize_imports_legacy_and_returns_central_path() {
        let legacy_dir = tempfile::tempdir().unwrap();
        let legacy = legacy_dir.path().join("config.toml");
        let original = "[yolink]\nmode = \"local\"\n# keep this comment\n";
        std::fs::write(&legacy, original).unwrap();

        let store_dir = tempfile::tempdir().unwrap();
        let store = hc_api::PluginConfigStore::new(store_dir.path());

        let map = centralize_plugin_configs(&store, [("plugin.yolink", legacy.to_str().unwrap())]);

        // Effective path is now the central file, and it's a byte-for-byte copy.
        let central = store.path_for("plugin.yolink");
        assert_eq!(map["plugin.yolink"], central.to_string_lossy());
        assert_eq!(std::fs::read_to_string(&central).unwrap(), original);
    }

    #[test]
    fn centralize_is_idempotent_and_authoritative_after_import() {
        let legacy_dir = tempfile::tempdir().unwrap();
        let legacy = legacy_dir.path().join("config.toml");
        std::fs::write(&legacy, "v = 1\n").unwrap();

        let store_dir = tempfile::tempdir().unwrap();
        let store = hc_api::PluginConfigStore::new(store_dir.path());

        centralize_plugin_configs(&store, [("plugin.a", legacy.to_str().unwrap())]);
        // A later legacy edit must not overwrite the now-authoritative central copy.
        std::fs::write(&legacy, "v = 2\n").unwrap();
        let map = centralize_plugin_configs(&store, [("plugin.a", legacy.to_str().unwrap())]);

        assert_eq!(
            map["plugin.a"],
            store.path_for("plugin.a").to_string_lossy()
        );
        assert_eq!(store.read("plugin.a").unwrap(), "v = 1\n");
    }

    #[test]
    fn centralize_falls_back_to_legacy_path_when_nothing_to_import() {
        // No file at the legacy path and no central file → effective path is the
        // legacy string verbatim, matching pre-centralization behavior exactly.
        let store_dir = tempfile::tempdir().unwrap();
        let store = hc_api::PluginConfigStore::new(store_dir.path());

        let map = centralize_plugin_configs(
            &store,
            [("plugin.missing", "plugins/hc-missing/config/config.toml")],
        );

        assert_eq!(
            map["plugin.missing"],
            "plugins/hc-missing/config/config.toml"
        );
        assert!(!store.exists("plugin.missing"));
    }
}
