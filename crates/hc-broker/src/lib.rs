//! `hc-broker` — embedded MQTT broker for homeCore.
//!
//! Wraps [`rumqttd`] to provide an in-process MQTT broker.  Handles lifecycle,
//! optional TLS, and per-client credential enforcement.
//!
//! ## Authentication
//!
//! When `BrokerConfig::clients` is non-empty the broker enables password
//! authentication.  Each client must present its `id` as the MQTT username and
//! the matching `password`.  Connections that supply wrong or missing credentials
//! are rejected at the CONNECT packet stage.
//!
//! ## TLS
//!
//! Set `cert_path`, `key_path`, and `tls_port` to listen on a second TLS port
//! in addition to the plain-text port.  Rustls is used (PEM certificate + key).
//!
//! ## Topics
//!
//! Every login homeCore made (plugins, runtimes, device logins) is checked on
//! every publish, subscription and will through [`BrokerConfig::topic_checks`]
//! (a check added to the vendored rumqttd, see `vendor/rumqttd/HOMECORE.md`):
//! a plugin uses only its own topics and devices, a device login stays
//! outside `homecore/`. `[[broker.clients]]` entries are not checked: their
//! `allow_pub` / `allow_sub` are still only used to generate an external
//! broker's config.

pub mod connections;
pub mod knocked;
pub use connections::{
    Connection, Connections, ConnectionsLayer, DenyEntry, DenyError, DenyList, Login,
};
pub use knocked::{KnockedOff, KnockedOffLayer, Knocks};

use anyhow::{Context, Result};
use rumqttd::{
    Broker as RumqttdBroker, Config, ConnectionSettings, RouterConfig, ServerSettings, TlsConfig,
};
use std::collections::HashMap;
use std::net::{Ipv4Addr, SocketAddrV4};

/// What core watches and decides about the broker's connections: who is
/// connected (from its log, see [`connections`]) and who is refused.
#[derive(Clone, Default)]
pub struct BrokerWatch {
    pub connections: Connections,
    pub deny: DenyList,
}

impl std::fmt::Debug for BrokerWatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("BrokerWatch")
    }
}
use std::sync::Arc;
use tracing::{info, warn};

/// A configured client first, then core's live list.
///
/// The live check runs on a blocking thread: it may hash a password, and the
/// broker's own threads carry every connected client's traffic.
async fn check_login(
    fixed: &HashMap<String, String>,
    live: &LiveLogins,
    watch: &BrokerWatch,
    client_id: String,
    user: String,
    pass: String,
) -> bool {
    // rumqttd runs this inside the connection's span: which one it is, and
    // where it comes from, when the log said so.
    let conn = watch.connections.current();
    let peer = conn.and_then(|c| watch.connections.peer_of(c));
    // Core itself logs in under another client id to take it over
    // (`hc_mqtt_client::take_over`): its user is core's own, and with the
    // right password it is never refused, whatever the deny list says of
    // the client id or the address. A wrong password still fails below.
    let core_itself = watch.deny.is_protected(&user);
    let denied = if core_itself {
        None
    } else {
        watch.deny.refuses(&client_id, peer.map(|p| p.ip()))
    };
    if let Some(entry) = denied {
        let from = peer.map_or_else(|| "an unknown address".to_string(), |p| p.to_string());
        tracing::warn!(
            %client_id,
            peer = ?peer,
            deny_id = %entry.id,
            "Broker refused the login of client {client_id} from {from}: it matches deny list entry {} (until {}). \
             Its logins are refused until the entry expires or is removed from the broker's deny list",
            entry.id,
            entry.expires_at
        );
        if let Some(c) = conn {
            watch
                .connections
                .note_login(c, &user, Login::Denied(entry.id));
        }
        return false;
    }
    let accepted = login_ok(fixed, live, client_id, user.clone(), pass).await;
    if let Some(c) = conn {
        let login = if accepted {
            Login::Accepted
        } else {
            Login::Refused
        };
        watch.connections.note_login(c, &user, login);
    }
    accepted
}

/// Whether the credentials are good: a configured client's, or one core made.
async fn login_ok(
    fixed: &HashMap<String, String>,
    live: &LiveLogins,
    client_id: String,
    user: String,
    pass: String,
) -> bool {
    // A configured client's id is its own: the broker drops whoever holds a
    // client id when another connects with it, so any login using
    // `internal.core` would push core itself off.
    if fixed.contains_key(&client_id) && client_id != user {
        tracing::warn!(
            %client_id,
            "Broker refused a login by user {user} with client id {client_id}: that client id belongs to the \
             configured login {client_id}, and letting it in would push that client off the broker. \
             The client must connect with its own client id"
        );
        return false;
    }
    if let Some(expected) = fixed.get(&user) {
        return same_bytes(expected.as_bytes(), pass.as_bytes());
    }
    let live = live.0.clone();
    let accepted = tokio::task::spawn_blocking(move || live(&client_id, &user, &pass))
        .await
        .unwrap_or(false);
    if !accepted {
        tracing::debug!("broker login refused: not a configured client or a login core made");
    }
    accepted
}

/// Constant-time equality, so a refused login says nothing about how close it was.
pub fn same_bytes(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Per-client credential and ACL entry.
///
/// `allow_pub` / `allow_sub` are stored as metadata (for documentation and
/// external broker config generation) but are not enforced by the embedded
/// rumqttd broker.
#[derive(Debug, Clone)]
pub struct ClientAcl {
    pub client_id: String,
    pub password: String,
    /// Topic patterns this client may publish to (metadata, not enforced by embedded broker).
    pub allow_pub: Vec<String>,
    /// Topic patterns this client may subscribe to (metadata, not enforced by embedded broker).
    pub allow_sub: Vec<String>,
}

/// Logins core creates as it goes: plugin runtimes, and every plugin core
/// installs or places, each with its own password.
///
/// Asked only when a username is not one of `[[broker.clients]]`, with the
/// username and password from the CONNECT packet, and answered from core's
/// current state, so a login works the moment it is made and stops the moment
/// it is removed. It may be slow (a password hash, a small file read): the
/// broker runs it on a blocking thread.
#[derive(Clone)]
pub struct LiveLogins(pub Arc<LoginCheck>);

/// `(client id, username, password) -> accepted`.
pub type LoginCheck = dyn Fn(&str, &str, &str) -> bool + Send + Sync;

impl std::fmt::Debug for LiveLogins {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("LiveLogins")
    }
}

/// homeCore's check of every publish, subscription and will of a login it
/// made: `(username, topic or filter, access) -> allowed`. Not asked for
/// `[[broker.clients]]` entries (unrestricted, as before) or in-process links.
#[derive(Clone)]
pub struct TopicChecks(pub Arc<dyn Fn(&str, &str, Access) -> bool + Send + Sync>);

impl std::fmt::Debug for TopicChecks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("TopicChecks")
    }
}

pub use rumqttd::Access;

/// Configuration for the embedded broker.
#[derive(Debug, Clone)]
pub struct BrokerConfig {
    pub host: String,
    /// Plain-text MQTT v3.1.1 port (used by Gen1 devices and the internal core client).
    pub port: u16,
    /// Optional MQTT v5 port for Gen2/Gen3 devices (e.g. Shelly Plus/Pro).
    /// When set, a second listener is started that speaks MQTT v5.
    pub v5_port: Option<u16>,
    /// Optional TLS port.  Requires `cert_path` and `key_path` to be set.
    pub tls_port: Option<u16>,
    /// Path to PEM-encoded server certificate (for TLS listener).
    pub cert_path: Option<String>,
    /// Path to PEM-encoded private key (for TLS listener).
    pub key_path: Option<String>,
    /// Registered clients.  If non-empty, the broker requires credentials.
    pub clients: Vec<ClientAcl>,
    /// Logins core makes, accepted beside `clients` whenever credentials are
    /// required. Ignored while `clients` is empty: a broker with no clients
    /// asks for no login at all, as it always has.
    pub live_logins: Option<LiveLogins>,
    /// What each of those logins may publish and subscribe to. Without it,
    /// any login may use any topic (rumqttd's own behaviour).
    pub topic_checks: Option<TopicChecks>,
    /// Who is connected, and who is refused. Refusing works only when the
    /// broker asks for logins (`clients` is non-empty).
    pub watch: BrokerWatch,
}

impl Default for BrokerConfig {
    fn default() -> Self {
        Self {
            host: "0.0.0.0".into(),
            port: 1883,
            v5_port: Some(1884),
            tls_port: None,
            cert_path: None,
            key_path: None,
            clients: vec![],
            live_logins: None,
            topic_checks: None,
            watch: BrokerWatch::default(),
        }
    }
}

/// What the broker keeps of messages already published, for each topic filter
/// somebody has subscribed to: `LOG_SEGMENTS` pieces of this many bytes, the
/// oldest dropped first.
///
/// Every message is added to the log of each filter it matches and stays there
/// until the log is full, delivered or not, so a full log per busy filter
/// (`homecore/#`, a device bridge's own branch) is memory homeCore holds for
/// good: 8 MB each. It was 1 GB each until 0.3.30, and a house's memory grew
/// with every message for days.
///
/// It is also how far a subscriber may fall behind before it loses the oldest
/// messages: thousands of device reports, or 32 messages of the largest size.
const LOG_SEGMENT_BYTES: usize = 1024 * 1024;
const LOG_SEGMENTS: usize = 8;

/// Owns the embedded `rumqttd` broker.
pub struct Broker {
    config: BrokerConfig,
}

impl Broker {
    pub fn new(config: BrokerConfig) -> Self {
        Self { config }
    }

    /// Build a `rumqttd::Config` from our `BrokerConfig`.
    fn build_config(&self) -> Config {
        // Checked by `validate_safety` before anything is bound.
        let host = self.bind_ip().unwrap_or(Ipv4Addr::LOCALHOST);

        let mut router = RouterConfig {
            max_connections: 1000,
            // Also the most retained messages a new QoS 0 subscription is
            // given (rumqttd drops the rest), so it is sized for a house, not
            // a batch: core's own client subscribes at QoS 0 for this.
            max_outgoing_packet_count: 100_000,
            max_segment_size: LOG_SEGMENT_BYTES,
            max_segment_count: LOG_SEGMENTS,
            ..Default::default()
        };

        // Build auth map: client_id → password.
        // rumqttd checks (username, password) from the MQTT CONNECT packet.
        // The plugin SDK and internal client both set username = client_id.
        let auth: Option<HashMap<String, String>> = if self.config.clients.is_empty() {
            None
        } else {
            let map: HashMap<String, String> = self
                .config
                .clients
                .iter()
                .map(|c| (c.client_id.clone(), c.password.clone()))
                .collect();
            info!(
                clients = map.len(),
                "Broker logins are checked: {} configured in [[broker.clients]], plus the logins homeCore makes for its plugins; any other login is refused",
                map.len()
            );
            Some(map)
        };

        let mut connection_settings = ConnectionSettings {
            connection_timeout_ms: 5000,
            max_payload_size: 262_144,
            max_inflight_count: 200,
            auth: auth.clone(),
            external_auth: None,
            dynamic_filters: false,
        };
        // Every login goes through one check, which also holds the deny list:
        // rumqttd asks the handler instead of its own map whenever one is set.
        self.config.watch.deny.set_enforced(auth.is_some());
        if let Some(fixed) = auth {
            let live = self
                .config
                .live_logins
                .clone()
                .unwrap_or_else(|| LiveLogins(Arc::new(|_, _, _| false)));
            let watch = self.config.watch.clone();
            let fixed = Arc::new(fixed);
            // Topics: `[[broker.clients]]` entries and in-process links as
            // before; every login core made, as homeCore says.
            if let Some(checks) = self.config.topic_checks.clone() {
                let fixed = fixed.clone();
                router.authorizer = Some(rumqttd::Authorizer(Arc::new(
                    move |user: Option<&str>, _client_id: &str, topic: &str, access: Access| {
                        match user {
                            None => true,
                            Some(u) if fixed.contains_key(u) => true,
                            Some(u) => (checks.0)(u, topic, access),
                        }
                    },
                )));
            }
            connection_settings.set_auth_handler(
                move |client_id: String, user: String, pass: String| {
                    let fixed = fixed.clone();
                    let live = live.clone();
                    let watch = watch.clone();
                    async move { check_login(&fixed, &live, &watch, client_id, user, pass).await }
                },
            );
        }

        // Plain-text MQTT v3.1.1 listener (Gen1 devices + internal core client).
        let tcp = ServerSettings {
            name: "homecore-tcp".into(),
            listen: SocketAddrV4::new(host, self.config.port).into(),
            tls: None,
            next_connection_delay_ms: 1,
            connections: connection_settings.clone(),
        };

        let mut v4_servers = HashMap::new();
        v4_servers.insert("tcp".to_string(), tcp);

        // Optional MQTT v5 listener on a separate port (Gen2/Gen3 devices).
        // v4 and v5 cannot share a port — rumqttd binds each map entry independently.
        let mut v5_servers = HashMap::new();
        if let Some(v5_port) = self.config.v5_port {
            let tcp_v5 = ServerSettings {
                name: "homecore-tcp-v5".into(),
                listen: SocketAddrV4::new(host, v5_port).into(),
                tls: None,
                next_connection_delay_ms: 1,
                connections: connection_settings.clone(),
            };
            v5_servers.insert("tcp-v5".to_string(), tcp_v5);
            info!(
                port = v5_port,
                "Broker also listening for MQTT v5 clients (Gen2/Gen3 devices) on {host}:{v5_port}, as broker.v5_port asks"
            );
        }

        // Optional TLS listener (v3.1.1).
        if let (Some(tls_port), Some(cert), Some(key)) = (
            self.config.tls_port,
            &self.config.cert_path,
            &self.config.key_path,
        ) {
            let tls_config = TlsConfig::Rustls {
                capath: None,
                certpath: cert.clone(),
                keypath: key.clone(),
            };

            if tls_config.validate_paths() {
                let tls = ServerSettings {
                    name: "homecore-tls".into(),
                    listen: SocketAddrV4::new(host, tls_port).into(),
                    tls: Some(tls_config),
                    next_connection_delay_ms: 1,
                    connections: connection_settings,
                };
                v4_servers.insert("tls".to_string(), tls);
                info!(
                    port = tls_port,
                    cert = %cert,
                    "Broker also listening for MQTT over TLS on {host}:{tls_port}, with the certificate {cert}"
                );
            } else {
                warn!(
                    cert = %cert,
                    key = %key,
                    "Broker is not listening for TLS on port {tls_port}: the certificate {cert} or key {key} \
                     (broker.cert_path, broker.key_path) was not found. Plain MQTT still works; \
                     fix the paths and restart homeCore to turn TLS on"
                );
            }
        }

        Config {
            id: 0,
            router,
            v4: Some(v4_servers),
            v5: if v5_servers.is_empty() {
                None
            } else {
                Some(v5_servers)
            },
            ws: None,
            cluster: None,
            console: None,
            bridge: None,
            metrics: Default::default(),
            prometheus: Default::default(),
        }
    }

    /// The address `[broker] host` names. Anything that isn't an IPv4 address
    /// (or `localhost`) is refused: it used to mean every interface, so a
    /// broker meant for this machine alone (`::1`, a typo) was open to the
    /// network.
    fn bind_ip(&self) -> Result<Ipv4Addr> {
        let host = self.config.host.trim();
        if host.eq_ignore_ascii_case("localhost") {
            return Ok(Ipv4Addr::LOCALHOST);
        }
        host.parse().map_err(|_| {
            anyhow::anyhow!(
                "[broker] host = {host:?} is not an IPv4 address the broker can listen on. \
                 Use 127.0.0.1 for this machine only, or 0.0.0.0 for every interface."
            )
        })
    }

    /// Refuse to start the embedded broker in the most dangerous configuration:
    /// bound to a non-loopback address with no `[[broker.clients]]` configured.
    /// rumqttd does not enforce topic ACLs, so anonymous + remotely-reachable
    /// means anything on the LAN can publish to any topic — including device
    /// command and core management topics.
    ///
    /// Operators who genuinely want this combination (e.g. behind an isolated
    /// VLAN with external firewall) can set `HC_ALLOW_ANONYMOUS_REMOTE_BROKER=1`
    /// to bypass the check; the guard still emits a loud `error!` log.
    fn validate_safety(&self) -> Result<()> {
        let host = self.bind_ip()?;
        let is_loopback_only = host.is_loopback();
        let anonymous = self.config.clients.is_empty();

        if is_loopback_only || !anonymous {
            return Ok(());
        }

        if std::env::var("HC_ALLOW_ANONYMOUS_REMOTE_BROKER").as_deref() == Ok("1") {
            tracing::error!(
                host = %self.config.host,
                "Broker is listening on {} with no logins: there is no [[broker.clients]], and \
                 HC_ALLOW_ANONYMOUS_REMOTE_BROKER=1 allows it. Anyone reachable on this network \
                 can publish to any topic, device commands included. This is unsafe outside an \
                 isolated VLAN; add [[broker.clients]] or set broker.host to 127.0.0.1",
                self.config.host
            );
            return Ok(());
        }

        anyhow::bail!(
            "[broker] is bound to {host} (non-loopback) with no [[broker.clients]] \
             credentials configured. The embedded rumqttd broker only enforces \
             CONNECT authentication — without credentials, anyone on this network \
             can publish to any topic.\n\n\
             Choose one:\n  \
               1. Set [broker].host = \"127.0.0.1\" to keep MQTT loopback-only.\n  \
               2. Add at least one [[broker.clients]] entry with credentials \
                  (see https://homecore.io/docs/administration/broker).\n  \
               3. If you understand the risk and have isolated this network \
                  another way, set HC_ALLOW_ANONYMOUS_REMOTE_BROKER=1."
        );
    }

    /// Every address the broker will listen on.
    fn listen_addrs(&self) -> Vec<SocketAddrV4> {
        // Checked by `validate_safety` before anything is bound.
        let host = self.bind_ip().unwrap_or(Ipv4Addr::LOCALHOST);
        let mut ports = vec![self.config.port];
        ports.extend(self.config.v5_port);
        if self.config.cert_path.is_some() && self.config.key_path.is_some() {
            ports.extend(self.config.tls_port);
        }
        ports
            .into_iter()
            .map(|p| SocketAddrV4::new(host, p))
            .collect()
    }

    /// Refuse to start when a port is already taken.
    ///
    /// rumqttd binds on its own threads and only logs a failure there, so a
    /// broker that could not bind used to leave homeCore running with no broker:
    /// its own client retrying forever, plugins never started, the API never
    /// up. The usual cause is another homeCore on the same ports, often one
    /// still shutting down. Trying each address here first turns that into an
    /// error at startup that says so. The ports are released before rumqttd
    /// binds them a moment later.
    fn check_ports(&self) -> Result<()> {
        for addr in self.listen_addrs() {
            if let Err(e) = std::net::TcpListener::bind(addr) {
                anyhow::bail!(
                    "the MQTT broker can't listen on {addr}: {e}. Another program has that \
                     port, often another homeCore still running or shutting down. Stop it \
                     and start again, or change the port under [broker] in homecore.toml."
                );
            }
        }
        Ok(())
    }

    /// Start the broker synchronously.  Blocks until the broker exits.
    /// Call [`Broker::spawn`] to run it in a background thread instead.
    pub fn start(self) -> Result<()> {
        self.validate_safety()?;
        let port = self.config.port;
        info!(
            port,
            "homeCore's own MQTT broker starting on {}:{port}", self.config.host
        );
        let mut broker = RumqttdBroker::new(self.build_config());
        broker.start().context("rumqttd broker exited")?;
        Ok(())
    }

    /// Spawn the broker on a dedicated OS thread.  Returns after the broker
    /// has had a brief moment to bind its port.
    pub fn spawn(self) -> Result<()> {
        // Run the safety check on the calling thread so a misconfigured broker
        // aborts startup rather than logging an error in a background thread
        // and letting homeCore continue without a working broker.
        self.validate_safety()?;
        self.check_ports()?;
        let port = self.config.port;
        // Known before the thread starts, so whoever reads it straight after
        // `spawn` returns (the API, a test) isn't racing the broker thread.
        self.config
            .watch
            .deny
            .set_enforced(!self.config.clients.is_empty());
        std::thread::Builder::new()
            .name("hc-broker".into())
            .spawn(move || {
                if let Err(e) = self.start() {
                    tracing::error!(
                        error = %e,
                        "homeCore's own MQTT broker on port {port} stopped: {e:#}. homeCore keeps running, \
                         but plugins and devices cannot connect to it until homeCore is restarted"
                    );
                }
            })
            .context("failed to spawn broker thread")?;
        // Brief sleep so the broker is ready before callers try to connect.
        std::thread::sleep(std::time::Duration::from_millis(300));
        info!(
            port,
            "homeCore's own MQTT broker is up on port {port}; plugins and devices can connect"
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(host: &str, with_creds: bool) -> BrokerConfig {
        BrokerConfig {
            host: host.into(),
            port: 1883,
            v5_port: None,
            tls_port: None,
            cert_path: None,
            key_path: None,
            clients: if with_creds {
                vec![ClientAcl {
                    client_id: "internal.core".into(),
                    password: "x".into(),
                    allow_pub: vec![],
                    allow_sub: vec![],
                }]
            } else {
                vec![]
            },
            live_logins: None,
            topic_checks: None,
            watch: BrokerWatch::default(),
        }
    }

    fn live(user: &'static str, pass: &'static str) -> LiveLogins {
        LiveLogins(Arc::new(move |_, u, p| u == user && p == pass))
    }

    fn fixed() -> HashMap<String, String> {
        HashMap::from([("internal.core".to_string(), "x".to_string())])
    }

    #[tokio::test]
    async fn a_configured_client_logs_in_by_its_password() {
        let l = live("plugin.a", "secret");
        assert!(
            check_login(
                &fixed(),
                &l,
                &BrokerWatch::default(),
                "internal.core".into(),
                "internal.core".into(),
                "x".into()
            )
            .await
        );
        assert!(
            !check_login(
                &fixed(),
                &l,
                &BrokerWatch::default(),
                "internal.core".into(),
                "internal.core".into(),
                "y".into()
            )
            .await
        );
    }

    #[tokio::test]
    async fn a_login_core_made_is_accepted_beside_the_configured_ones() {
        let l = live("plugin.a", "secret");
        assert!(
            check_login(
                &fixed(),
                &l,
                &BrokerWatch::default(),
                "plugin.a".into(),
                "plugin.a".into(),
                "secret".into()
            )
            .await
        );
        assert!(
            !check_login(
                &fixed(),
                &l,
                &BrokerWatch::default(),
                "plugin.a".into(),
                "plugin.a".into(),
                "wrong".into()
            )
            .await
        );
        assert!(
            !check_login(
                &fixed(),
                &l,
                &BrokerWatch::default(),
                "plugin.b".into(),
                "plugin.b".into(),
                "secret".into()
            )
            .await
        );
    }

    /// A live check that would accept anything must not widen a configured
    /// client: the configured password decides for that name.
    #[tokio::test]
    async fn a_configured_name_is_never_handed_to_the_live_list() {
        let anything = LiveLogins(Arc::new(|_, _, _| true));
        assert!(
            !check_login(
                &fixed(),
                &anything,
                &BrokerWatch::default(),
                "internal.core".into(),
                "internal.core".into(),
                "y".into()
            )
            .await
        );
    }

    /// Nobody else may connect as a configured client: it would push that
    /// client (core itself) off the broker.
    #[tokio::test]
    async fn a_configured_clients_id_is_its_own() {
        let anything = LiveLogins(Arc::new(|_, _, _| true));
        assert!(
            !check_login(
                &fixed(),
                &anything,
                &BrokerWatch::default(),
                "internal.core".into(),
                "tasmota-plug".into(),
                "pw".into()
            )
            .await
        );
        assert!(
            check_login(
                &fixed(),
                &anything,
                &BrokerWatch::default(),
                "DVES_1A2B3C".into(),
                "tasmota-plug".into(),
                "pw".into()
            )
            .await
        );
    }

    /// Core takes a client id over by logging in under it as itself: the
    /// deny list refusing that client id mustn't stop it, but a wrong
    /// password still does.
    #[tokio::test]
    async fn cores_own_take_over_is_never_denied() {
        let watch = BrokerWatch {
            deny: DenyList::protecting(["internal.core"]),
            ..BrokerWatch::default()
        };
        watch
            .deny
            .add(
                Some("plugin.hue".into()),
                None,
                chrono::Duration::hours(1),
                None,
                None,
            )
            .unwrap();
        let l = live("plugin.hue", "secret");
        let f = fixed();
        let login = |user: &str, pass: &str| {
            check_login(
                &f,
                &l,
                &watch,
                "plugin.hue".into(),
                user.into(),
                pass.into(),
            )
        };
        assert!(!login("plugin.hue", "secret").await, "the plugin is denied");
        assert!(login("internal.core", "x").await, "core takes it over");
        assert!(!login("internal.core", "y").await);
    }

    #[test]
    fn a_port_already_in_use_is_refused_at_startup() {
        let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut c = cfg("127.0.0.1", false);
        c.port = taken.local_addr().unwrap().port();
        let err = Broker::new(c.clone())
            .check_ports()
            .unwrap_err()
            .to_string();
        assert!(err.contains(&c.port.to_string()), "{err}");
        assert!(err.contains("another homeCore"), "{err}");

        drop(taken);
        Broker::new(c).check_ports().expect("free once released");
    }

    #[test]
    fn same_bytes_compares_whole_values() {
        assert!(same_bytes(b"abc", b"abc"));
        assert!(!same_bytes(b"abc", b"abd"));
        assert!(!same_bytes(b"abc", b"ab"));
    }

    /// A host that isn't an IPv4 address used to bind every interface:
    /// `::1` or a typo, meant for this machine, opened the broker to the LAN.
    #[test]
    fn a_host_that_is_not_an_ipv4_address_is_refused() {
        for host in ["::1", "127.0.0.l", "homecore.lan", ""] {
            let err = Broker::new(cfg(host, true))
                .validate_safety()
                .expect_err(host)
                .to_string();
            assert!(err.contains("not an IPv4 address"), "{err}");
        }
        let local = Broker::new(cfg("localhost", false));
        local.validate_safety().expect("localhost is loopback");
        assert!(local.listen_addrs().iter().all(|a| a.ip().is_loopback()));
    }

    #[test]
    fn loopback_with_no_creds_is_allowed() {
        Broker::new(cfg("127.0.0.1", false))
            .validate_safety()
            .expect("loopback + anonymous is the safe default");
    }

    #[test]
    fn non_loopback_with_creds_is_allowed() {
        Broker::new(cfg("0.0.0.0", true))
            .validate_safety()
            .expect("credentials gate the LAN-reachable broker");
    }

    // Refuse-and-override behaviors share a process-global env var, so they
    // run together to avoid racing parallel test threads.
    #[test]
    fn non_loopback_anonymous_refuses_unless_overridden() {
        std::env::remove_var("HC_ALLOW_ANONYMOUS_REMOTE_BROKER");
        let err = Broker::new(cfg("0.0.0.0", false))
            .validate_safety()
            .expect_err("loopback-bound anonymous broker should refuse to start");
        let msg = format!("{err}");
        assert!(msg.contains("HC_ALLOW_ANONYMOUS_REMOTE_BROKER"));
        assert!(msg.contains("[[broker.clients]]"));

        std::env::set_var("HC_ALLOW_ANONYMOUS_REMOTE_BROKER", "1");
        let result = Broker::new(cfg("0.0.0.0", false)).validate_safety();
        std::env::remove_var("HC_ALLOW_ANONYMOUS_REMOTE_BROKER");
        result.expect("override env should bypass the safety check");
    }
}
