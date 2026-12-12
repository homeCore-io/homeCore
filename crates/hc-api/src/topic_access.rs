//! What each broker login may publish and subscribe to, for the embedded
//! broker (it checks every message through this) — the same rules core puts
//! in Mosquitto's dynamic security (`mosquitto_logins`).
//!
//! - homeCore itself, `[[broker.clients]]` entries and in-process links:
//!   anything, as before.
//! - A plugin (or runtime): its own `homecore/plugins/<id>/…`, events, the
//!   system topics, every device's state to read, and its own devices to
//!   write and take commands for. Its own devices are those in its branch
//!   (`homecore/devices/<instance>/…`) and, on the flat topics still accepted
//!   until the transition ends, those no other plugin provides. It may never
//!   subscribe in a way that would hand it another plugin's commands.
//! - A device that logs in itself: anything outside `homecore/`.
//!
//! See `claude-notes/plans/plugin_identity.md` §3–§4.

use hc_types::device_id::{instance_of, owning_instance, DEVICE_WRITES};

/// Publishing or subscribing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TopicUse {
    Publish,
    Subscribe,
}

/// Who a login is, as far as topics go.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Who {
    /// homeCore, a `[[broker.clients]]` entry, an in-process link.
    Anyone,
    /// A plugin or runtime, by its plugin id.
    Plugin(String),
    /// A device that logs in itself.
    DeviceLogin,
    /// Not a login core knows: nothing.
    Nobody,
}

/// What the check needs to know of the house.
pub trait Houses {
    /// The plugin that provides a device, if the device is known.
    fn owner_of(&self, device_id: &str) -> Option<String>;
    /// Whether `id` is a plugin or runtime core knows (installed, placed,
    /// listed, a runtime).
    fn is_plugin(&self, id: &str) -> bool;
    /// Whether `name` is the instance (branch) of a plugin core knows.
    fn is_instance(&self, name: &str) -> bool;
}

/// May `who` publish to `topic` / subscribe to the filter `topic`?
pub fn may(who: &Who, topic: &str, use_: TopicUse, house: &impl Houses) -> bool {
    // A topic to publish to has no wildcards.
    if use_ == TopicUse::Publish && topic.contains(['+', '#']) {
        return false;
    }
    match who {
        Who::Anyone => true,
        Who::Nobody => false,
        Who::DeviceLogin => !in_homecore(topic),
        Who::Plugin(me) => plugin_may(me, topic, use_, house),
    }
}

/// Whether a topic or filter can reach `homecore/…`.
fn in_homecore(topic: &str) -> bool {
    let first = topic.split('/').next().unwrap_or_default();
    // `#` and `+` at the top reach it too; a shared subscription is its filter.
    if let Some(rest) = topic.strip_prefix("$share/") {
        return rest
            .split_once('/')
            .is_some_and(|(_, filter)| in_homecore(filter));
    }
    matches!(first, "homecore" | "#" | "+")
}

fn plugin_may(me: &str, topic: &str, use_: TopicUse, house: &impl Houses) -> bool {
    // A shared subscription is judged by its filter.
    let topic = match topic.strip_prefix("$share/") {
        Some(rest) => match rest.split_once('/') {
            Some((_, filter)) => filter,
            None => return false,
        },
        None => topic,
    };
    let levels: Vec<&str> = topic.split('/').collect();
    match levels.as_slice() {
        ["homecore", "plugins", id, ..] => *id == me,
        ["homecore", "events", ..] => use_ == TopicUse::Publish,
        ["homecore", "system", ..] => use_ == TopicUse::Subscribe,
        ["homecore", "devices", rest @ ..] => match use_ {
            TopicUse::Publish => may_write_device(me, rest, house),
            TopicUse::Subscribe => may_read_devices(me, rest, house),
        },
        _ => false,
    }
}

/// Whether `device` is this plugin's to speak for: its own, or (on the flat
/// topics) one no other plugin provides.
// TRANSITION(plugin-identity): only flat topics need this owner lookup; remove with them.
fn is_mine_or_free(me: &str, device: &str, house: &impl Houses) -> bool {
    // An id with an instance is that instance's, registered or not.
    if let Some(instance) = owning_instance(device) {
        return instance == instance_of(me);
    }
    match house.owner_of(device) {
        None => true,
        Some(owner) if owner.is_empty() || owner == me => true,
        // A device seen before it registered carries a guessed owner (its
        // id's prefix), which is no plugin: it is free.
        Some(owner) => !(owner.starts_with("core.") || house.is_plugin(&owner)),
    }
}

/// A publish under `homecore/devices/`: `rest` is what follows.
fn may_write_device(me: &str, rest: &[&str], house: &impl Houses) -> bool {
    let mine = instance_of(me);
    // In its own branch: `<instance>/<local>/<write>`.
    if rest.len() >= 3 && rest[0] == mine && is_write(&rest[2..]) {
        return true;
    }
    // TRANSITION(plugin-identity): flat writes; remove with the flat topics.
    // Flat: `<device>/<write>`.
    rest.len() >= 2 && is_write(&rest[1..]) && is_mine_or_free(me, rest[0], house)
}

fn is_write(suffix: &[&str]) -> bool {
    let joined = suffix.join("/");
    DEVICE_WRITES.contains(&joined.as_str())
}

/// A subscription under `homecore/devices/`: reading any device is fine;
/// a filter that could deliver a command must be for its own devices only.
///
/// Command topics are `<device>/cmd` (flat) and `<instance>/<local>/cmd`
/// (branch). A filter that can match one must start with this plugin's own
/// instance, or with a device of its own (or free) that is no other
/// plugin's instance name, and then only reach that device's flat `cmd`.
fn may_read_devices(me: &str, rest: &[&str], house: &impl Houses) -> bool {
    if rest.is_empty() {
        return false;
    }
    let mine = instance_of(me);
    let wild = |l: &str| l == "+" || l == "#";
    // Whether this filter could deliver some command topic.
    let reaches_cmd = match rest {
        _ if rest.contains(&"#") => true,
        [_, last] => *last == "cmd" || *last == "+",
        [_, _, last] => *last == "cmd" || *last == "+",
        _ => false,
    };
    if !reaches_cmd {
        return true;
    }
    let first = rest[0];
    if first == mine {
        return true;
    }
    // TRANSITION(plugin-identity): flat command subscriptions; remove with the flat topics.
    // Otherwise only a flat device of its own: never a wildcard, never a
    // name that is another plugin's branch.
    if wild(first) || house.is_instance(first) || !is_mine_or_free(me, first, house) {
        return false;
    }
    // A three-level filter there can only be a branch command
    // (`<first>/<local>/cmd`), and `first` is no branch of its own.
    !matches!(rest, [_, _, last] if *last == "cmd" || *last == "+")
}

/// How long who a login is, and which plugins there are, are kept before
/// being looked up again: the broker asks on every message.
const REMEMBER: std::time::Duration = std::time::Duration::from_secs(10);
/// How often [`TopicGate::refresh_now`] should run, off the broker's thread,
/// so the broker never waits on the lookups: well inside [`REMEMBER`].
pub const REFRESH_EVERY: std::time::Duration = std::time::Duration::from_secs(5);
/// A refusal of the same login and topic is logged once in this long.
const LOG_AGAIN: std::time::Duration = std::time::Duration::from_secs(600);

/// The check the embedded broker asks on every publish, subscription and
/// will of a login core made (plugins, runtimes, device logins).
pub struct TopicGate {
    logins: crate::plugin_runtimes::BrokerLogins,
    state: hc_state::StateStore,
    /// Where refusals are announced (the `refused` alert).
    bus: Option<hc_core::EventBus>,
    memo: std::sync::Mutex<Memo>,
    /// Whether the last look at which plugins there are failed (said once).
    load_failed: std::sync::atomic::AtomicBool,
}

#[derive(Default)]
struct Memo {
    at: Option<std::time::Instant>,
    who: std::collections::HashMap<String, Who>,
    plugins: std::collections::HashSet<String>,
    instances: std::collections::HashSet<String>,
    logged: std::collections::HashMap<(String, String), std::time::Instant>,
}

impl TopicGate {
    pub fn new(
        logins: crate::plugin_runtimes::BrokerLogins,
        state: hc_state::StateStore,
        bus: Option<hc_core::EventBus>,
    ) -> Self {
        Self {
            logins,
            state,
            bus,
            memo: Default::default(),
            load_failed: Default::default(),
        }
    }

    /// May the login `user` publish to / subscribe to `topic`?
    pub fn allows(&self, user: &str, topic: &str, use_: TopicUse) -> bool {
        let mut memo = self.memo.lock().unwrap_or_else(|e| e.into_inner());
        if memo.at.is_none_or(|at| at.elapsed() > REMEMBER) {
            self.refresh(&mut memo);
        }
        let who = match memo.who.get(user) {
            Some(w) => w.clone(),
            None => {
                let w = self.classify(user, &memo.plugins);
                memo.who.insert(user.to_string(), w.clone());
                w
            }
        };
        let house = Lookup {
            state: &self.state,
            plugins: &memo.plugins,
            instances: &memo.instances,
        };
        let ok = may(&who, topic, use_, &house);
        if !ok {
            let key = (user.to_string(), topic.to_string());
            let due = memo
                .logged
                .get(&key)
                .is_none_or(|at| at.elapsed() > LOG_AGAIN);
            if due {
                memo.logged.retain(|_, at| at.elapsed() <= LOG_AGAIN);
                memo.logged.insert(key, std::time::Instant::now());
                tracing::warn!(
                    login = user,
                    topic,
                    ?use_,
                    "Broker refused: not this login's topic (another plugin's device, or \
                     outside what it may use)"
                );
                if let Some(bus) = &self.bus {
                    let owner = refused_owner(user, topic, &memo.plugins, |device| {
                        self.state
                            .get_device_shared(device)
                            .map(|d| d.plugin_id.clone())
                    });
                    let verb = match use_ {
                        TopicUse::Publish => "publishing to",
                        TopicUse::Subscribe => "subscribing to",
                    };
                    let _ = bus.publish(hc_types::event::Event::PluginRefused {
                        timestamp: chrono::Utc::now(),
                        plugin_id: user.to_string(),
                        what: format!("{verb} {topic}"),
                        owner,
                    });
                }
            }
        }
        ok
    }

    /// Look up again which plugins there are and who each login seen so far
    /// is, without holding up the broker: the reads happen before the memo is
    /// locked, and the broker then finds everything it asks about in memory.
    /// Run every few seconds off the broker's thread (see [`REFRESH_EVERY`]);
    /// [`Self::allows`] only does it itself if this hasn't run for
    /// [`REMEMBER`].
    pub fn refresh_now(&self) {
        let known: Vec<String> = {
            let memo = self.memo.lock().unwrap_or_else(|e| e.into_inner());
            memo.who.keys().cloned().collect()
        };
        let (plugins, instances) = self.load();
        let who = known
            .into_iter()
            .map(|user| {
                let w = self.classify(&user, &plugins);
                (user, w)
            })
            .collect();
        let mut memo = self.memo.lock().unwrap_or_else(|e| e.into_inner());
        memo.plugins = plugins;
        memo.instances = instances;
        memo.who = who;
        memo.at = Some(std::time::Instant::now());
    }

    fn refresh(&self, memo: &mut Memo) {
        let (plugins, instances) = self.load();
        memo.plugins = plugins;
        memo.instances = instances;
        memo.who.clear();
        memo.at = Some(std::time::Instant::now());
    }

    /// Which plugins there are, and their instances. A source that can't be
    /// read is said once when it starts failing (and again when it recovers):
    /// its plugins are left out meanwhile, so their logins may be refused.
    fn load(
        &self,
    ) -> (
        std::collections::HashSet<String>,
        std::collections::HashSet<String>,
    ) {
        use std::sync::atomic::Ordering;
        let mut plugins: std::collections::HashSet<String> = self
            .logins
            .listed
            .iter()
            .map(|(id, _)| id.clone())
            .collect();
        let mut failed = false;
        match std::fs::read_dir(&self.logins.config_plugins_dir) {
            Ok(dir) => {
                for entry in dir.flatten() {
                    let path = entry.path();
                    if path.extension().is_some_and(|e| e == "toml") {
                        if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                            plugins.insert(stem.to_string());
                        }
                    }
                }
            }
            Err(e) => {
                failed = true;
                if !self.load_failed.swap(true, Ordering::Relaxed) {
                    tracing::warn!(
                        dir = %self.logins.config_plugins_dir.display(),
                        error = %e,
                        "Broker topic checks can't list the plugins' config files; \
                         those plugins may be refused until it can"
                    );
                }
            }
        }
        match self.logins.runtimes.list() {
            Ok(runtimes) => {
                for rt in runtimes {
                    plugins.insert(rt.plugin_id);
                }
            }
            Err(e) => {
                failed = true;
                if !self.load_failed.swap(true, Ordering::Relaxed) {
                    tracing::warn!(
                        error = %format!("{e:#}"),
                        "Broker topic checks can't read the plugin runtimes; \
                         their plugins may be refused until it can"
                    );
                }
            }
        }
        if !failed && self.load_failed.swap(false, Ordering::Relaxed) {
            tracing::info!("Broker topic checks can read the plugins again");
        }
        let mut instances: std::collections::HashSet<String> =
            plugins.iter().map(|p| instance_of(p).to_string()).collect();
        instances.insert("core".into());
        (plugins, instances)
    }

    /// Who a login is, in the order the broker accepts them.
    fn classify(&self, user: &str, plugins: &std::collections::HashSet<String>) -> Who {
        if matches!(self.logins.runtimes.by_plugin_id(user), Ok(Some(_))) {
            return Who::Plugin(user.to_string());
        }
        let device = self
            .logins
            .devices
            .as_ref()
            .is_some_and(|d| d.has(user) && !self.logins.is_reserved_client_id(user));
        if device {
            return Who::DeviceLogin;
        }
        if plugins.contains(user) {
            return Who::Plugin(user.to_string());
        }
        Who::Nobody
    }
}

/// Whose devices a refused topic is, for the `refused` alert: the plugin
/// whose branch it is in (`homecore/devices/hue/…` → `plugin.hue`), or whose
/// instance a flat dotted id names, else a flat device's registered plugin.
/// `None` when it is no one's, or the login's own.
fn refused_owner(
    user: &str,
    topic: &str,
    plugins: &std::collections::HashSet<String>,
    owner_of: impl Fn(&str) -> Option<String>,
) -> Option<String> {
    let first = topic.strip_prefix("homecore/devices/")?.split('/').next()?;
    let instance = match owning_instance(first) {
        Some(i) => i,
        None => first,
    };
    let owner = if instance == "core" {
        Some("core".to_string())
    } else {
        plugins
            .iter()
            .filter(|p| instance_of(p) == instance)
            .min()
            .cloned()
            .or_else(|| owner_of(first))
    };
    owner.filter(|o| !o.is_empty() && o != user)
}

struct Lookup<'a> {
    state: &'a hc_state::StateStore,
    plugins: &'a std::collections::HashSet<String>,
    instances: &'a std::collections::HashSet<String>,
}

impl Houses for Lookup<'_> {
    fn owner_of(&self, device_id: &str) -> Option<String> {
        self.state
            .get_device_shared(device_id)
            .map(|d| d.plugin_id.clone())
    }
    fn is_plugin(&self, id: &str) -> bool {
        self.plugins.contains(id)
    }
    fn is_instance(&self, name: &str) -> bool {
        self.instances.contains(name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    struct House(HashMap<&'static str, &'static str>);
    impl Houses for House {
        fn owner_of(&self, device_id: &str) -> Option<String> {
            self.0.get(device_id).map(|s| s.to_string())
        }
        fn is_plugin(&self, id: &str) -> bool {
            id.starts_with("plugin.")
        }
        fn is_instance(&self, name: &str) -> bool {
            matches!(name, "hue" | "wled" | "core")
        }
    }

    fn house() -> House {
        House(HashMap::from([
            ("hue_1", "plugin.hue"),
            ("wled_1", "plugin.wled"),
            ("mode_night", "core.mode"),
            ("tasmota_plug", "tasmota"),
        ]))
    }

    fn hue_may(topic: &str, use_: TopicUse) -> bool {
        may(&Who::Plugin("plugin.hue".into()), topic, use_, &house())
    }

    use TopicUse::{Publish as P, Subscribe as S};

    #[test]
    fn a_plugin_speaks_on_its_own_topics_only() {
        assert!(hue_may("homecore/plugins/plugin.hue/register", P));
        assert!(hue_may("homecore/plugins/plugin.hue/#", S));
        assert!(!hue_may("homecore/plugins/plugin.wled/register", P));
        assert!(!hue_may("homecore/plugins/plugin.wled/#", S));
        assert!(!hue_may("homecore/plugins/+/register", P));
        assert!(!hue_may("homecore/plugins/#", S));
        assert!(hue_may("homecore/events/scene", P));
        assert!(!hue_may("homecore/events/#", S));
        assert!(hue_may("homecore/system/tz", S));
        assert!(!hue_may("homecore/system/tz", P));
        assert!(!hue_may("stat/plug/POWER", P));
        assert!(!hue_may("#", S));
    }

    #[test]
    fn a_plugin_writes_its_own_devices_and_free_ones_only() {
        assert!(hue_may("homecore/devices/hue_1/state", P));
        assert!(hue_may("homecore/devices/hue_1/state/partial", P));
        assert!(hue_may("homecore/devices/hue_1/cmd/result", P));
        assert!(
            hue_may("homecore/devices/hue_new/state", P),
            "not yet known"
        );
        assert!(
            hue_may("homecore/devices/tasmota_plug/state", P),
            "a guessed owner"
        );
        assert!(!hue_may("homecore/devices/wled_1/state", P));
        assert!(!hue_may("homecore/devices/wled_1/availability", P));
        assert!(!hue_may("homecore/devices/mode_night/state", P));
        assert!(
            !hue_may("homecore/devices/hue_1/cmd", P),
            "commands are core's"
        );
        assert!(!hue_may("homecore/devices/+/state", P));
        // Its branch.
        assert!(hue_may("homecore/devices/hue/x/state", P));
        assert!(hue_may("homecore/devices/hue/x/state/partial", P));
        assert!(!hue_may("homecore/devices/wled/x/state", P));
        assert!(!hue_may("homecore/devices/hue/x/cmd", P));
        // An id with an instance is that instance's, even unregistered and
        // even on the flat topics.
        assert!(hue_may("homecore/devices/hue.y/state", P));
        assert!(!hue_may("homecore/devices/wled.y/state", P));
        assert!(!hue_may("homecore/devices/wled.y/cmd/result", P));
    }

    #[test]
    fn a_plugin_reads_any_state_but_only_its_own_commands() {
        assert!(hue_may("homecore/devices/+/state", S));
        assert!(hue_may("homecore/devices/+/state/partial", S));
        assert!(hue_may("homecore/devices/wled_1/state", S));
        assert!(hue_may("homecore/devices/+/+/state", S));
        assert!(hue_may("homecore/devices/hue_1/cmd", S));
        assert!(hue_may("homecore/devices/hue_new/cmd", S));
        assert!(!hue_may("homecore/devices/wled_1/cmd", S));
        assert!(!hue_may("homecore/devices/+/cmd", S));
        assert!(hue_may("homecore/devices/hue.y/cmd", S));
        assert!(!hue_may("homecore/devices/wled.y/cmd", S));
        assert!(!hue_may("homecore/devices/wled_1/+", S));
        assert!(!hue_may("homecore/devices/#", S));
        assert!(!hue_may("homecore/devices/wled_1/#", S));
        assert!(hue_may("homecore/devices/hue_1/#", S));
        // Its branch.
        assert!(hue_may("homecore/devices/hue/+/cmd", S));
        assert!(hue_may("homecore/devices/hue/#", S));
        assert!(!hue_may("homecore/devices/wled/+/cmd", S));
        assert!(!hue_may("homecore/devices/+/+/cmd", S));
        assert!(!hue_may("homecore/devices/wled/#", S));
        assert!(!hue_may("$share/g/homecore/devices/+/cmd", S));
        // A free flat device named like another plugin's branch reaches
        // that branch's commands: refused.
        assert!(!hue_may("homecore/devices/wled/#", S));
        assert!(!hue_may("homecore/devices/wled/+", S));
        assert!(hue_may("homecore/devices/wled/state", S));
        assert!(!hue_may("homecore/devices/hue_1/+/cmd", S));
        assert!(hue_may("homecore/devices/hue_1/cmd/result", S));
        assert!(hue_may("$share/g/homecore/devices/+/state", S));
    }

    /// The `refused` alert names the plugin whose devices the topic is.
    #[test]
    fn a_refusal_names_the_owning_plugin() {
        let plugins: std::collections::HashSet<String> =
            ["plugin.hue".to_string(), "plugin.wled".to_string()].into();
        let owner =
            |topic: &str| refused_owner("plugin.wled", topic, &plugins, |d| house().owner_of(d));
        assert_eq!(
            owner("homecore/devices/hue/x/state").as_deref(),
            Some("plugin.hue")
        );
        assert_eq!(
            owner("homecore/devices/hue/+/cmd").as_deref(),
            Some("plugin.hue")
        );
        assert_eq!(
            owner("homecore/devices/hue.y/state").as_deref(),
            Some("plugin.hue")
        );
        assert_eq!(
            owner("homecore/devices/hue_1/state").as_deref(),
            Some("plugin.hue")
        );
        assert_eq!(
            owner("homecore/devices/mode_night/state").as_deref(),
            Some("core.mode")
        );
        assert_eq!(owner("homecore/devices/wled/x/cmd"), None, "its own");
        assert_eq!(owner("homecore/devices/nobody/x/state"), None);
        assert_eq!(owner("homecore/plugins/plugin.hue/register"), None);
    }

    #[test]
    fn a_device_login_stays_outside_homecore() {
        let dev = Who::DeviceLogin;
        assert!(may(&dev, "stat/plug/POWER", P, &house()));
        assert!(may(&dev, "cmnd/plug/#", S, &house()));
        assert!(!may(&dev, "homecore/devices/hue_1/state", P, &house()));
        assert!(!may(&dev, "#", S, &house()));
        assert!(!may(&dev, "+/devices/x", S, &house()));
        assert!(!may(&dev, "$share/g/homecore/#", S, &house()));
    }

    #[test]
    fn homecore_and_hand_configured_clients_are_unchanged() {
        assert!(may(&Who::Anyone, "#", S, &house()));
        assert!(may(
            &Who::Anyone,
            "homecore/devices/wled_1/cmd",
            P,
            &house()
        ));
        assert!(!may(&Who::Nobody, "stat/x", P, &house()));
    }

    /// The refresh off the broker's thread picks up a newly installed plugin
    /// at once, and keeps who the logins already seen are, so the broker
    /// finds them in memory instead of looking them up again.
    #[tokio::test]
    async fn a_refresh_finds_new_plugins_and_keeps_known_logins() {
        let dir = tempfile::tempdir().unwrap();
        let db = std::sync::Arc::new(redb::Database::create(dir.path().join("t.redb")).unwrap());
        let plugins_dir = dir.path().join("plugins");
        std::fs::create_dir_all(&plugins_dir).unwrap();
        std::fs::write(plugins_dir.join("plugin.hue.toml"), "").unwrap();
        let state = hc_state::StateStore::open(
            &dir.path().join("s.redb").to_string_lossy(),
            &dir.path().join("h.db").to_string_lossy(),
        )
        .await
        .unwrap();
        let gate = TopicGate::new(
            crate::plugin_runtimes::BrokerLogins {
                runtimes: std::sync::Arc::new(hc_state::PluginRuntimeStore::new(db).unwrap()),
                config_plugins_dir: plugins_dir.clone(),
                listed: vec![],
                devices: None,
            },
            state,
            None,
        );
        let hue_state = "homecore/devices/hue/light_1/state";
        let wled_state = "homecore/devices/wled/strip_1/state";
        assert!(gate.allows("plugin.hue", hue_state, TopicUse::Publish));
        assert!(!gate.allows("plugin.wled", wled_state, TopicUse::Publish));

        std::fs::write(plugins_dir.join("plugin.wled.toml"), "").unwrap();
        gate.refresh_now();
        assert!(gate.allows("plugin.wled", wled_state, TopicUse::Publish));
        let memo = gate.memo.lock().unwrap();
        assert!(matches!(memo.who.get("plugin.hue"), Some(Who::Plugin(p)) if p == "plugin.hue"));
        assert!(memo.at.is_some_and(|at| at.elapsed() < REMEMBER));
    }
}
