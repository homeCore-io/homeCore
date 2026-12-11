//! The logins homeCore makes, kept in an external Mosquitto broker.
//!
//! The embedded broker checks core's logins live (installed and placed
//! plugins, runtimes, device logins; see `plugin_runtimes::BrokerLogins`).
//! Mosquitto can't ask core, so with `[broker] external_url` core keeps them
//! in Mosquitto's dynamic-security plugin instead, over
//! `$CONTROL/dynamic-security/v1`, with each plugin's topic permissions.
//!
//! **Permissions are fixed per plugin instance**, never per device: a
//! device coming or going changes nothing in the broker, so no plugin is
//! disconnected for it (a role's permissions changing disconnects every
//! login holding it). See `claude-notes/plans/plugin_identity.md` §4.
//!
//! - `hc.plugin.<id>`: its own `homecore/plugins/<id>/#`, `homecore/events/#`
//!   and `homecore/system/#` (the time zone); its devices' branch
//!   `homecore/devices/<instance>/<local>/…` for what a plugin writes about
//!   a device, and the commands sent there.
//! - `hc.devices.read`: hear any device's state, availability and schema
//!   (the thermostat reads other plugins' sensors), never another plugin's
//!   commands. Ranked below `hc.plugin.<id>`.
//! - `hc.device-login`: devices that connect themselves (Tasmota, Shelly, …):
//!   any topic outside `homecore/`.
//!
//! Flat device topics (`homecore/devices/<id>/…`, from before instances) are
//! not allowed on Mosquitto: they can't be told apart by owner without a
//! rule per device. A plugin on an SDK from before instances works with the
//! embedded broker only.
//!
//! Clients homeCore made carry a `textname` starting `homeCore:`, so a start
//! can tell them from the broker's own and remove the ones no longer wanted.
//! Core keeps only hashes of runtime and device-login secrets, so those can
//! be put in Mosquitto only when they are made; one missing at start is
//! reported, and a new key fixes it.

use hc_core::EventBus;
use hc_mqtt_client::PublishHandle;
use hc_types::device_id::{instance_of, valid_instance};
use hc_types::event::Event;
use serde_json::{json, Value};
use std::collections::{BTreeSet, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{oneshot, Mutex};
use tracing::{debug, info, warn};

pub const CONTROL_TOPIC: &str = "$CONTROL/dynamic-security/v1";
pub const RESPONSE_TOPIC: &str = "$CONTROL/dynamic-security/v1/response";

/// Asking a broker that doesn't answer yet, after the first quick asks.
const RETRY_SLOW: Duration = Duration::from_secs(60);
/// Retrying a reconcile the broker didn't fully take: doubling up to the max.
const RETRY_FIRST: Duration = Duration::from_secs(30);
const RETRY_MAX: Duration = Duration::from_secs(600);

const DEVICES_READ: &str = "hc.devices.read";
// TRANSITION(plugin-identity): the per-device layout's roles, removed at the
// first start of this version (`hc.owned.<id>` and `hc.devices.any`).
const LEGACY_DEVICES_ANY: &str = "hc.devices.any";
const DEVICE_LOGIN: &str = "hc.device-login";
const MADE_BY_US: &str = "homeCore:";
/// What Mosquitto's first start makes: a login that reads and writes every
/// topic. homeCore removes it when it takes the broker over (only while it
/// still has Mosquitto's own description: one a person set up is theirs).
const DEMO_CLIENT: &str = "democlient";
const DEMO_TEXT: &str = "Demonstration client";

/// The topics a plugin writes for a device (the SDKs' set).
const DEVICE_WRITES: [&str; 6] = [
    "state",
    "state/partial",
    "availability",
    "schema",
    "alerts",
    "cmd/result",
];

/// Which kind of login, as marked in Mosquitto.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Plugin,
    Runtime,
    DeviceLogin,
}

impl Kind {
    fn textname(self) -> &'static str {
        match self {
            Kind::Plugin => "homeCore: plugin",
            Kind::Runtime => "homeCore: runtime",
            Kind::DeviceLogin => "homeCore: device login",
        }
    }
}

fn acl(acltype: &str, topic: impl Into<String>, allow: bool) -> Value {
    json!({ "acltype": acltype, "topic": topic.into(), "allow": allow })
}

/// A name usable inside a topic filter: no wildcards, no levels.
fn topic_safe(name: &str) -> bool {
    !name.is_empty() && !name.contains(['+', '#', '/']) && !name.starts_with('$')
}

fn plugin_role(id: &str) -> String {
    format!("hc.plugin.{id}")
}

// TRANSITION(plugin-identity): only to remove the per-device layout's roles.
fn owned_role(id: &str) -> String {
    format!("hc.owned.{id}")
}

/// A plugin's (or runtime's) own topics, and its devices' branch.
pub fn plugin_acls(id: &str) -> Vec<Value> {
    let own = format!("homecore/plugins/{id}/#");
    let mut acls = vec![
        acl("publishClientSend", own.clone(), true),
        acl("subscribePattern", own.clone(), true),
        acl("publishClientReceive", own, true),
        acl("publishClientSend", "homecore/events/#", true),
        acl("subscribePattern", "homecore/system/#", true),
        acl("publishClientReceive", "homecore/system/#", true),
    ];
    let instance = instance_of(id);
    if valid_instance(instance) {
        let branch = format!("homecore/devices/{instance}/+");
        acls.extend(
            DEVICE_WRITES
                .iter()
                .map(|w| acl("publishClientSend", format!("{branch}/{w}"), true)),
        );
        acls.push(acl("subscribePattern", format!("{branch}/cmd"), true));
        acls.push(acl("publishClientReceive", format!("{branch}/cmd"), true));
    }
    acls
}

/// Any device's reports, for every plugin; no one's commands. A plugin's
/// own commands are allowed by its own role, which ranks above this one.
pub fn devices_read_acls() -> Vec<Value> {
    let mut acls = Vec::new();
    for kind in ["state", "state/partial", "availability", "schema"] {
        let topic = format!("homecore/devices/+/+/{kind}");
        acls.push(acl("subscribePattern", topic.clone(), true));
        acls.push(acl("publishClientReceive", topic, true));
    }
    // Delivery is allowed unless refused: refuse every command, in either
    // shape (core also sends a flat copy during the transition).
    for topic in ["homecore/devices/+/cmd", "homecore/devices/+/+/cmd"] {
        let mut deny = acl("publishClientReceive", topic, false);
        deny["priority"] = json!(1);
        acls.push(deny);
    }
    acls
}

/// A device that connects itself: anything but homeCore's own topics.
pub fn device_login_acls() -> Vec<Value> {
    let mut acls = Vec::new();
    for kind in [
        "publishClientSend",
        "subscribePattern",
        "publishClientReceive",
    ] {
        let mut deny = acl(kind, "homecore/#", false);
        deny["priority"] = json!(1);
        acls.push(deny);
        acls.push(acl(kind, "#", true));
    }
    acls
}

/// The roles of a plugin or runtime login.
fn plugin_client_roles(id: &str) -> Vec<Value> {
    vec![
        json!({ "rolename": plugin_role(id), "priority": 3 }),
        json!({ "rolename": DEVICES_READ, "priority": 1 }),
    ]
}

/// "Make it so" for a role: create it, or replace its permissions.
fn put_role(name: &str, acls: Vec<Value>) -> [Value; 2] {
    [
        json!({ "command": "createRole", "rolename": name, "acls": acls.clone() }),
        json!({ "command": "modifyRole", "rolename": name, "acls": acls }),
    ]
}

/// Whether a login's description marks it as one homeCore made.
fn made_by_us(textname: Option<&str>) -> bool {
    textname.is_some_and(|t| t.starts_with(MADE_BY_US))
}

fn harmless(error: &str) -> bool {
    error.contains("already exists") || error.contains("not found")
}

type Pending = Arc<Mutex<HashMap<String, oneshot::Sender<Value>>>>;

/// homeCore's logins in an external Mosquitto: see the module docs.
pub struct MosquittoLogins {
    publish: PublishHandle,
    pending: Pending,
    seq: AtomicU64,
    /// Each plugin login as last put in the broker (id → password), to
    /// tell what changed in `config/plugins`.
    applied: Mutex<HashMap<String, String>>,
    /// Set once the broker answered and was brought in line: until then,
    /// and for a broker without dynamic security, every change is a no-op.
    on: std::sync::atomic::AtomicBool,
}

impl MosquittoLogins {
    /// Start listening for the broker's answers on `bus` (core's own client
    /// must subscribe to [`RESPONSE_TOPIC`]).
    pub fn start(publish: PublishHandle, bus: &EventBus) -> Arc<Self> {
        let me = Arc::new(Self {
            publish,
            pending: Arc::new(Mutex::new(HashMap::new())),
            seq: AtomicU64::new(0),
            applied: Mutex::new(HashMap::new()),
            on: std::sync::atomic::AtomicBool::new(false),
        });
        let pending = Arc::clone(&me.pending);
        let mut rx = bus.subscribe();
        tokio::spawn(async move {
            loop {
                match rx.recv().await {
                    Ok(Event::MqttMessage { topic, payload, .. }) if topic == RESPONSE_TOPIC => {
                        let Ok(body) = serde_json::from_slice::<Value>(&payload) else {
                            continue;
                        };
                        let mut map = pending.lock().await;
                        for r in body["responses"].as_array().into_iter().flatten() {
                            if let Some(tx) =
                                r["correlationData"].as_str().and_then(|c| map.remove(c))
                            {
                                let _ = tx.send(r.clone());
                            }
                        }
                    }
                    Ok(_) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                        debug!("Mosquitto logins: missed {n} bus messages");
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        });
        me
    }

    /// Send commands as one batch; each answer, or `None` if none came.
    async fn send(&self, commands: Vec<Value>, wait: Duration) -> Vec<Option<Value>> {
        let mut waits = Vec::with_capacity(commands.len());
        let mut batch = Vec::with_capacity(commands.len());
        {
            let mut map = self.pending.lock().await;
            for mut c in commands {
                let id = format!("hc-{}", self.seq.fetch_add(1, Ordering::Relaxed));
                c["correlationData"] = json!(id);
                let (tx, rx) = oneshot::channel();
                map.insert(id.clone(), tx);
                waits.push((id, rx));
                batch.push(c);
            }
        }
        let body = json!({ "commands": batch });
        if let Err(e) = self.publish.publish_json(CONTROL_TOPIC, &body, false).await {
            warn!(error = %e, "Mosquitto logins: could not send to the broker");
        }
        let deadline = tokio::time::Instant::now() + wait;
        let mut answers = Vec::with_capacity(waits.len());
        for (id, rx) in waits {
            match tokio::time::timeout_at(deadline, rx).await {
                Ok(Ok(answer)) => answers.push(Some(answer)),
                _ => {
                    self.pending.lock().await.remove(&id);
                    answers.push(None);
                }
            }
        }
        answers
    }

    /// Send commands, logging any that failed (bar "already exists" and
    /// "not found", which "make it so" expects).
    async fn apply(&self, what: &str, commands: Vec<Value>) -> bool {
        let names: Vec<String> = commands
            .iter()
            .map(|c| c["command"].as_str().unwrap_or("?").to_string())
            .collect();
        let answers = self.send(commands, Duration::from_secs(5)).await;
        let mut ok = true;
        for (name, answer) in names.iter().zip(answers) {
            match answer {
                None => {
                    warn!(what, command = %name, "Mosquitto logins: the broker did not answer");
                    ok = false;
                }
                Some(a) => {
                    if let Some(error) = a["error"].as_str().filter(|e| !harmless(e)) {
                        warn!(what, command = %name, error, "Mosquitto logins: refused");
                        ok = false;
                    }
                }
            }
        }
        ok
    }

    /// Whether the broker answers dynamic-security commands from core.
    pub async fn available(&self) -> bool {
        let answer = self
            .send(
                vec![json!({ "command": "getDefaultACLAccess" })],
                Duration::from_secs(3),
            )
            .await;
        matches!(answer.first(), Some(Some(a)) if a.get("error").is_none())
    }

    /// Whether `user` is a login in the broker that homeCore didn't make,
    /// which core must neither change nor delete: a device login named
    /// `admin` would otherwise take over Mosquitto's own admin. `None` when
    /// the broker doesn't answer, since then it can't be told.
    async fn foreign(&self, user: &str) -> Option<bool> {
        let answer = self
            .send(
                vec![json!({ "command": "getClient", "username": user })],
                Duration::from_secs(5),
            )
            .await
            .pop()
            .flatten();
        let Some(a) = answer else {
            warn!(
                user,
                "Mosquitto logins: the broker didn't answer, so this login is left as it is"
            );
            return None;
        };
        let foreign = match a["data"]["client"].as_object() {
            // Not there: homeCore may make it.
            None => false,
            Some(c) => !made_by_us(c.get("textname").and_then(Value::as_str)),
        };
        if foreign {
            warn!(
                user,
                "Mosquitto logins: a login of this name is in the broker and homeCore didn't \
                 make it, so it is left alone. Rename one of them."
            );
        }
        Some(foreign)
    }

    /// The logins in the broker: the ones homeCore made, by kind (with
    /// Mosquitto's demo login, which it removes), and the names of the rest,
    /// which it never touches.
    async fn logins(&self) -> Option<(HashMap<String, String>, BTreeSet<String>)> {
        let answer = self
            .send(
                vec![json!({ "command": "listClients", "verbose": true })],
                Duration::from_secs(5),
            )
            .await
            .pop()
            .flatten()?;
        let mut ours = HashMap::new();
        let mut theirs = BTreeSet::new();
        for c in answer["data"]["clients"].as_array()? {
            let Some(name) = c["username"].as_str() else {
                continue;
            };
            let text = c["textname"].as_str();
            let demo = name == DEMO_CLIENT && text.is_some_and(|t| t.starts_with(DEMO_TEXT));
            if made_by_us(text) || demo {
                ours.insert(name.to_string(), text.unwrap_or_default().to_string());
            } else {
                theirs.insert(name.to_string());
            }
        }
        Some((ours, theirs))
    }

    /// Bring the broker in line with homeCore at start: the shared roles,
    /// every plugin's login, and nothing homeCore no longer has.
    ///
    /// `plugins`: installed, placed and listed plugins with their passwords.
    /// `runtimes` and `device_logins`: ids only (core keeps hashes); `None`
    /// when core couldn't read them, which leaves those in the broker alone.
    ///
    /// `true` when the broker took every command.
    pub async fn reconcile(
        &self,
        plugins: Vec<(String, String)>,
        runtimes: Option<Vec<String>>,
        device_logins: Option<Vec<String>>,
    ) -> bool {
        let Some((existing, theirs)) = self.logins().await else {
            warn!("Mosquitto logins: the broker did not list its logins; not reconciled");
            return false;
        };
        let Plan {
            commands,
            plugins,
            runtimes,
            device_logins,
            missing,
            missing_runtimes,
        } = plan_reconcile(&existing, &theirs, plugins, runtimes, device_logins);
        let ok = self.apply("reconcile", commands).await;
        info!(
            plugins,
            runtimes, device_logins, ok, "Mosquitto logins: the broker matches homeCore"
        );
        if !missing.is_empty() || !missing_runtimes.is_empty() {
            warn!(
                ?missing,
                ?missing_runtimes,
                "Mosquitto logins: these logins are not in the broker and homeCore keeps only \
                 a hash of their secret; reset each one's password to put it there"
            );
        }
        ok
    }

    /// Whether core is keeping its logins in the broker.
    pub fn is_on(&self) -> bool {
        self.on.load(Ordering::Acquire)
    }

    /// Take the broker over: once it answers, bring it in line with homeCore,
    /// then follow device registrations and `config/plugins`. Until the
    /// broker answers (no dynamic security yet, or core refused), every
    /// change is a no-op and it is asked again each minute; a reconcile the
    /// broker didn't fully take is tried again, less often each time.
    pub async fn take_over(self: &Arc<Self>, logins: crate::plugin_runtimes::BrokerLogins) {
        // Core's client may still be connecting and subscribing: ~45 s of
        // quick asks (each waits 3 s), then one a minute.
        const QUICK: u32 = 15;
        let mut asked = 0u32;
        while !self.available().await {
            asked += 1;
            if asked == QUICK {
                warn!(
                    "The external broker did not answer dynamic-security commands: homeCore \
                     can't add its own logins there (installed plugins, runtimes, device \
                     logins). Load Mosquitto's dynamic-security plugin and let internal.core \
                     use $CONTROL/dynamic-security/# (`hc-cli broker generate-mosquitto-config` \
                     does both), or add those logins to the broker yourself. homeCore keeps \
                     asking once a minute."
                );
            }
            if asked >= QUICK {
                tokio::time::sleep(RETRY_SLOW).await;
            }
        }
        if asked >= QUICK {
            info!("The external broker answers dynamic-security commands now; taking it over");
        }
        let ok = self.reconcile_now(&logins).await;
        self.on.store(true, Ordering::Release);
        self.follow_plugin_configs(logins.clone());
        if !ok {
            let me = Arc::clone(self);
            tokio::spawn(async move {
                let mut wait = RETRY_FIRST;
                loop {
                    warn!(
                        retry_in_secs = wait.as_secs(),
                        "Mosquitto logins: the broker didn't take every login; trying again"
                    );
                    tokio::time::sleep(wait).await;
                    if me.reconcile_now(&logins).await {
                        info!("Mosquitto logins: the broker took every login");
                        break;
                    }
                    wait = (wait * 2).min(RETRY_MAX);
                }
            });
        }
    }

    /// Reconcile with what homeCore has now. `true` when the broker took it all.
    async fn reconcile_now(&self, logins: &crate::plugin_runtimes::BrokerLogins) -> bool {
        // One that can't be read is `None`: its logins stay in the broker,
        // since core couldn't put them back (it keeps only hashes).
        let runtimes = match logins.runtimes.list() {
            Ok(list) => Some(list.into_iter().map(|r| r.plugin_id).collect()),
            Err(e) => {
                warn!(error = %e, "Mosquitto logins: runtimes can't be read; their logins are left as they are");
                None
            }
        };
        let device_logins = match logins.devices.as_ref().map(|d| d.users()) {
            None => Some(Vec::new()),
            Some(Ok(users)) => Some(users),
            Some(Err(e)) => {
                warn!(error = %format!("{e:#}"), "Mosquitto logins: device logins can't be read; theirs are left as they are");
                None
            }
        };
        let plugins = logins.plugin_passwords();
        let ok = self
            .reconcile(plugins.clone(), runtimes, device_logins)
            .await;
        *self.applied.lock().await = plugins.into_iter().collect();
        ok
    }

    /// Put plugin logins in line with their config files.
    async fn sync_plugins(&self, logins: &crate::plugin_runtimes::BrokerLogins) {
        let wanted: HashMap<String, String> = logins.plugin_passwords().into_iter().collect();
        let mut applied = self.applied.lock().await.clone();
        // Only what the broker took counts as done: the rest is tried again
        // at the next check.
        for (id, password) in &wanted {
            if applied.get(id) != Some(password) {
                info!(plugin = %id, "Mosquitto logins: plugin login added or changed");
                if self.put_plugin(id, password, Kind::Plugin).await {
                    applied.insert(id.clone(), password.clone());
                }
            }
        }
        let gone: Vec<String> = applied
            .keys()
            .filter(|id| !wanted.contains_key(*id))
            .cloned()
            .collect();
        for id in gone {
            info!(plugin = %id, "Mosquitto logins: plugin login removed");
            if self.remove_plugin(&id).await {
                applied.remove(&id);
            }
        }
        *self.applied.lock().await = applied;
    }

    /// Follow `config/plugins` (install, placement, config edits, removal,
    /// restore) as it changes, and every minute in case a change was missed.
    fn follow_plugin_configs(self: &Arc<Self>, logins: crate::plugin_runtimes::BrokerLogins) {
        use notify::Watcher;
        let (tx, mut rx) = tokio::sync::mpsc::channel::<()>(16);
        let watcher = notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
            if res.is_ok() {
                let _ = tx.try_send(());
            }
        });
        let watcher = match watcher {
            Ok(mut w) => match w.watch(
                &logins.config_plugins_dir,
                notify::RecursiveMode::NonRecursive,
            ) {
                Ok(()) => Some(w),
                Err(e) => {
                    warn!(error = %e, "Mosquitto logins: not watching config/plugins; checking every minute");
                    None
                }
            },
            Err(e) => {
                warn!(error = %e, "Mosquitto logins: not watching config/plugins; checking every minute");
                None
            }
        };
        let me = Arc::clone(self);
        tokio::spawn(async move {
            let _watcher = watcher;
            let mut every = tokio::time::interval(Duration::from_secs(60));
            every.tick().await;
            loop {
                tokio::select! {
                    Some(()) = rx.recv() => {
                        // Let a write finish (and its neighbours land).
                        tokio::time::sleep(Duration::from_millis(300)).await;
                        while rx.try_recv().is_ok() {}
                    }
                    _ = every.tick() => {}
                }
                me.sync_plugins(&logins).await;
            }
        });
    }

    /// A plugin's or runtime's login (made, or its password changed).
    /// `false` when the broker didn't take it and it is worth trying again.
    pub async fn put_plugin(&self, id: &str, password: &str, kind: Kind) -> bool {
        if !self.is_on() {
            return true;
        }
        if !topic_safe(id) {
            warn!(id, "Mosquitto logins: not a usable login name");
            return true;
        }
        match self.foreign(id).await {
            None => return false,
            Some(true) => return true,
            Some(false) => {}
        }
        let mut commands = Vec::new();
        commands.extend(put_role(&plugin_role(id), plugin_acls(id)));
        commands.extend(put_client(
            id,
            Some(password),
            kind,
            plugin_client_roles(id),
        ));
        self.apply("plugin login", commands).await
    }

    /// A plugin's or runtime's login is gone. `false` when the broker didn't
    /// take it and it is worth trying again.
    pub async fn remove_plugin(&self, id: &str) -> bool {
        if !self.is_on() {
            return true;
        }
        match self.foreign(id).await {
            None => return false,
            Some(true) => return true,
            Some(false) => {}
        }
        let commands = vec![
            json!({ "command": "deleteClient", "username": id }),
            json!({ "command": "deleteRole", "rolename": plugin_role(id) }),
        ];
        self.apply("plugin login removed", commands).await
    }

    /// A device login (made, or its password reset).
    pub async fn put_device_login(&self, user: &str, password: &str) {
        if !self.is_on() {
            return;
        }
        if self.foreign(user).await != Some(false) {
            return;
        }
        let roles = vec![json!({ "rolename": DEVICE_LOGIN })];
        self.apply(
            "device login",
            put_client(user, Some(password), Kind::DeviceLogin, roles).to_vec(),
        )
        .await;
    }

    pub async fn remove_device_login(&self, user: &str) {
        if !self.is_on() {
            return;
        }
        if self.foreign(user).await != Some(false) {
            return;
        }
        self.apply(
            "device login removed",
            vec![json!({ "command": "deleteClient", "username": user })],
        )
        .await;
    }
}

/// What a reconcile sends, and what it counts.
struct Plan {
    commands: Vec<Value>,
    plugins: usize,
    runtimes: usize,
    device_logins: usize,
    /// Device logins and runtimes core has but the broker doesn't.
    missing: Vec<String>,
    missing_runtimes: Vec<String>,
}

/// The commands that bring the broker in line with homeCore, given the
/// logins in it: `existing` (homeCore's, name → textname) and `theirs`.
/// `None` runtimes or device logins: core couldn't read them, so those in
/// the broker are kept as they are.
fn plan_reconcile(
    existing: &HashMap<String, String>,
    theirs: &BTreeSet<String>,
    plugins: Vec<(String, String)>,
    runtimes: Option<Vec<String>>,
    device_logins: Option<Vec<String>>,
) -> Plan {
    let (keep_runtimes, keep_devices) = (runtimes.is_none(), device_logins.is_none());
    let unread = |text: &str| {
        (keep_runtimes && text == Kind::Runtime.textname())
            || (keep_devices && text == Kind::DeviceLogin.textname())
    };
    let (runtimes, device_logins) = (
        runtimes.unwrap_or_default(),
        device_logins.unwrap_or_default(),
    );
    // Logins of the same name that homeCore didn't make are left alone.
    let not_theirs = |id: &str| {
        let free = !theirs.contains(id);
        if !free {
            warn!(
                login = id,
                "Mosquitto logins: a login of this name is in the broker and homeCore \
                 didn't make it, so it is left alone. Rename one of them."
            );
        }
        free
    };
    let plugins: Vec<(String, String)> = plugins
        .into_iter()
        .filter(|(id, _)| topic_safe(id) && not_theirs(id))
        .collect();
    let (runtimes, missing_runtimes): (Vec<String>, Vec<String>) = runtimes
        .into_iter()
        .filter(|id| topic_safe(id) && not_theirs(id))
        .partition(|id| existing.contains_key(id));
    let all: BTreeSet<String> = plugins
        .iter()
        .map(|(id, _)| id.clone())
        .chain(runtimes.iter().cloned())
        .collect();
    // A device login made before a plugin took its name gives way to the
    // plugin, as on the embedded broker (`BrokerLogins::accepts_as`).
    let device_logins: Vec<String> = device_logins
        .into_iter()
        .filter(|u| !all.contains(u) && !missing_runtimes.contains(u) && not_theirs(u))
        .collect();

    let mut commands = Vec::new();
    commands.extend(put_role(DEVICES_READ, devices_read_acls()));
    commands.extend(put_role(DEVICE_LOGIN, device_login_acls()));
    for id in &all {
        commands.extend(put_role(&plugin_role(id), plugin_acls(id)));
    }
    for (id, password) in &plugins {
        commands.extend(put_client(
            id,
            Some(password),
            Kind::Plugin,
            plugin_client_roles(id),
        ));
    }
    for id in &runtimes {
        commands.extend(put_client(id, None, Kind::Runtime, plugin_client_roles(id)));
    }
    let mut missing = Vec::new();
    for user in &device_logins {
        if existing.contains_key(user) {
            commands.extend(put_client(
                user,
                None,
                Kind::DeviceLogin,
                vec![json!({ "rolename": DEVICE_LOGIN })],
            ));
        } else {
            missing.push(user.clone());
        }
    }
    // What homeCore made and no longer has, and Mosquitto's demo login.
    let wanted: BTreeSet<&str> = all
        .iter()
        .map(String::as_str)
        .chain(device_logins.iter().map(String::as_str))
        .collect();
    for (name, text) in existing {
        if wanted.contains(name.as_str()) || unread(text) {
            continue;
        }
        commands.push(json!({ "command": "deleteClient", "username": name }));
        if text == Kind::Plugin.textname() || text == Kind::Runtime.textname() {
            commands.push(json!({ "command": "deleteRole", "rolename": plugin_role(name) }));
        }
    }
    // TRANSITION(plugin-identity): the per-device layout's roles. Deleting
    // a role a login holds disconnects it once; this layout never changes
    // per device, so that is the last time. "not found" once they are gone.
    commands.push(json!({ "command": "deleteRole", "rolename": LEGACY_DEVICES_ANY }));
    for (name, text) in existing {
        if text == Kind::Plugin.textname() || text == Kind::Runtime.textname() {
            commands.push(json!({ "command": "deleteRole", "rolename": owned_role(name) }));
        }
    }
    Plan {
        commands,
        plugins: plugins.len(),
        runtimes: runtimes.len(),
        device_logins: device_logins.len() - missing.len(),
        missing,
        missing_runtimes,
    }
}

/// "Make it so" for a login. `password: None` keeps the one it has.
fn put_client(user: &str, password: Option<&str>, kind: Kind, roles: Vec<Value>) -> Vec<Value> {
    let mut create = json!({
        "command": "createClient", "username": user,
        "textname": kind.textname(), "roles": roles.clone(),
    });
    let mut modify = json!({
        "command": "modifyClient", "username": user,
        "textname": kind.textname(), "roles": roles,
    });
    if let Some(p) = password {
        create["password"] = json!(p);
        modify["password"] = json!(p);
    }
    match password {
        Some(_) => vec![create, modify],
        // Without the secret it can only be updated, never made.
        None => vec![modify],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_logins_homecore_marked_are_its_own() {
        assert!(made_by_us(Some(Kind::Plugin.textname())));
        assert!(made_by_us(Some(Kind::DeviceLogin.textname())));
        assert!(!made_by_us(Some("Admin")));
        assert!(!made_by_us(Some("")));
        assert!(!made_by_us(None));
    }

    #[test]
    fn a_plugins_roles_are_fixed_whatever_devices_there_are() {
        let roles: Vec<String> = plugin_client_roles("plugin.a")
            .iter()
            .map(|r| format!("{}@{}", r["rolename"].as_str().unwrap(), r["priority"]))
            .collect();
        assert_eq!(roles, ["hc.plugin.plugin.a@3", "hc.devices.read@1"]);
    }

    #[test]
    fn a_plugin_writes_and_hears_commands_only_in_its_branch() {
        let acls = plugin_acls("plugin.hue");
        let of = |kind: &str| -> Vec<String> {
            acls.iter()
                .filter(|a| a["acltype"] == kind && a["allow"] == true)
                .map(|a| a["topic"].as_str().unwrap().to_string())
                .filter(|t| t.starts_with("homecore/devices/"))
                .collect()
        };
        assert_eq!(
            of("publishClientSend"),
            [
                "homecore/devices/hue/+/state",
                "homecore/devices/hue/+/state/partial",
                "homecore/devices/hue/+/availability",
                "homecore/devices/hue/+/schema",
                "homecore/devices/hue/+/alerts",
                "homecore/devices/hue/+/cmd/result",
            ]
        );
        assert_eq!(of("subscribePattern"), ["homecore/devices/hue/+/cmd"]);
        assert_eq!(of("publishClientReceive"), ["homecore/devices/hue/+/cmd"]);
        // A login with no instance name gets no device topics at all.
        assert!(plugin_acls("plugin.my_light").iter().all(|a| !a["topic"]
            .as_str()
            .unwrap()
            .starts_with("homecore/devices/")));
        // Everyone hears reports; no one hears commands from the shared role.
        let read = devices_read_acls();
        assert!(read
            .iter()
            .filter(|a| a["topic"].as_str().unwrap().contains("cmd"))
            .all(|a| a["acltype"] == "publishClientReceive" && a["allow"] == false));
    }

    /// With `HC_MOSQUITTO_LAYOUT=<file>`, writes the commands a reconcile
    /// would send for two plugins, to load into a real Mosquitto
    /// (`claude-notes/plans/plugin_identity.md`: checked on 2.1.4).
    #[test]
    fn layout_for_a_real_broker() {
        let Ok(path) = std::env::var("HC_MOSQUITTO_LAYOUT") else {
            return;
        };
        let mut commands = Vec::new();
        commands.extend(put_role(DEVICES_READ, devices_read_acls()));
        for (id, pw) in [("plugin.hue", "huepw"), ("plugin.wled", "wledpw")] {
            commands.extend(put_role(&plugin_role(id), plugin_acls(id)));
            commands.extend(put_client(
                id,
                Some(pw),
                Kind::Plugin,
                plugin_client_roles(id),
            ));
        }
        std::fs::write(path, json!({ "commands": commands }).to_string()).unwrap();
    }

    #[test]
    fn names_that_would_be_wildcards_are_refused() {
        assert!(topic_safe("hue_0017abc"));
        assert!(!topic_safe("a+b"));
        assert!(!topic_safe("a/b"));
        assert!(!topic_safe("#"));
        assert!(!topic_safe("$SYS"));
        assert!(!topic_safe(""));
    }

    #[test]
    fn a_device_login_cannot_touch_homecores_topics() {
        let acls = device_login_acls();
        let denies: Vec<&Value> = acls.iter().filter(|a| a["allow"] == false).collect();
        assert_eq!(denies.len(), 3);
        assert!(denies
            .iter()
            .all(|a| a["topic"] == "homecore/#" && a["priority"] == 1));
    }

    /// The last modifyClient of `user` in a plan: what the login is left as.
    fn last_modify<'a>(plan: &'a Plan, user: &str) -> Option<&'a Value> {
        plan.commands
            .iter()
            .rfind(|c| c["command"] == "modifyClient" && c["username"] == user)
    }

    /// A device login made before a plugin took its name gives way to the
    /// plugin, as on the embedded broker (`BrokerLogins::accepts_as`): the
    /// broker login stays the plugin's, with its roles and password.
    #[test]
    fn a_device_login_under_a_plugins_name_gives_way_to_the_plugin() {
        let existing =
            HashMap::from([("zwave-js".to_string(), Kind::Plugin.textname().to_string())]);
        let plan = plan_reconcile(
            &existing,
            &BTreeSet::new(),
            vec![("zwave-js".into(), "pw".into())],
            Some(vec![]),
            Some(vec!["zwave-js".into()]),
        );
        let last = last_modify(&plan, "zwave-js").unwrap();
        assert_eq!(last["textname"], Kind::Plugin.textname());
        assert_eq!(last["roles"], json!(plugin_client_roles("zwave-js")));
        assert_eq!(plan.device_logins, 0);
    }

    /// Core keeps only hashes of device-login and runtime secrets, so a login
    /// deleted from the broker can't be put back without a new password for
    /// every device. A `logins.toml` that doesn't parse (or a runtime store
    /// that can't be read) says nothing about which logins there are: those
    /// in the broker are kept, not deleted as gone.
    #[test]
    fn logins_core_could_not_read_are_kept_in_the_broker() {
        let existing = HashMap::from([
            (
                "tasmota-plug".to_string(),
                Kind::DeviceLogin.textname().to_string(),
            ),
            (
                "plugin.python-rt1".to_string(),
                Kind::Runtime.textname().to_string(),
            ),
            (
                "plugin.old".to_string(),
                Kind::Plugin.textname().to_string(),
            ),
        ]);
        let plan = plan_reconcile(&existing, &BTreeSet::new(), vec![], None, None);
        let deleted: Vec<&str> = plan
            .commands
            .iter()
            .filter(|c| c["command"] == "deleteClient")
            .map(|c| c["username"].as_str().unwrap())
            .collect();
        assert_eq!(deleted, ["plugin.old"]);
        assert!(!plan.commands.iter().any(
            |c| c["command"] == "deleteRole" && c["rolename"] == "hc.plugin.plugin.python-rt1"
        ));
        // Read and empty, they are gone.
        let plan = plan_reconcile(
            &existing,
            &BTreeSet::new(),
            vec![],
            Some(vec![]),
            Some(vec![]),
        );
        let deleted = plan
            .commands
            .iter()
            .filter(|c| c["command"] == "deleteClient")
            .count();
        assert_eq!(deleted, 3);
    }

    #[test]
    fn a_logins_file_that_doesnt_parse_lists_no_users() {
        let dir = tempfile::tempdir().unwrap();
        let devices = crate::mqtt_logins::DeviceLogins::new(dir.path());
        assert_eq!(devices.users().unwrap(), Vec::<String>::new());
        std::fs::write(dir.path().join("logins.toml"), "[[login]\nbroken").unwrap();
        assert!(devices.users().is_err());
    }

    /// A plugin installed while the broker doesn't answer (busy, restarting)
    /// is not taken as put there: the next check (each minute, or the next
    /// change in `config/plugins`) puts it, instead of never until a restart.
    #[tokio::test]
    async fn a_plugin_login_the_broker_did_not_take_is_tried_again() {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(redb::Database::create(dir.path().join("t.redb")).unwrap());
        let logins = crate::plugin_runtimes::BrokerLogins {
            runtimes: Arc::new(hc_state::PluginRuntimeStore::new(db).unwrap()),
            config_plugins_dir: dir.path().join("plugins"),
            listed: vec![],
            devices: None,
        };
        std::fs::create_dir_all(dir.path().join("plugins")).unwrap();
        std::fs::write(
            dir.path().join("plugins/plugin.hue.toml"),
            "[homecore]\npassword = \"pw\"\n",
        )
        .unwrap();
        // A broker that never answers: core's client isn't connected.
        let (client, _rx) = hc_mqtt_client::MqttClient::new(hc_mqtt_client::MqttClientConfig {
            broker_port: 1,
            ..Default::default()
        });
        let m = MosquittoLogins::start(client.publish_handle(), &EventBus::new(16));
        m.on.store(true, Ordering::Release);
        m.sync_plugins(&logins).await;
        assert!(
            !m.applied.lock().await.contains_key("plugin.hue"),
            "a login the broker never took is not recorded as put"
        );
    }

    #[test]
    fn a_login_without_its_secret_is_only_updated() {
        let cmds = put_client("u", None, Kind::Runtime, vec![]);
        assert_eq!(cmds.len(), 1);
        assert_eq!(cmds[0]["command"], "modifyClient");
        assert!(cmds[0].get("password").is_none());
        let cmds = put_client("u", Some("p"), Kind::Plugin, vec![]);
        assert_eq!(cmds[0]["command"], "createClient");
        assert_eq!(cmds[1]["password"], "p");
    }
}
