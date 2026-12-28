//! What each broker login may publish and subscribe to, for the embedded
//! broker (it checks every message through this) — the same rules core puts
//! in Mosquitto's dynamic security (`mosquitto_logins`).
//!
//! - homeCore itself, `[[broker.clients]]` entries and in-process links:
//!   anything, as before.
//! - A plugin (or runtime): its own `homecore/plugins/<id>/…`, events, the
//!   system topics, every device's state to read, and its own devices to
//!   write and take commands for: those in its branch,
//!   `homecore/devices/<instance>/<local id>/…`. It may never subscribe in a
//!   way that would hand it another plugin's commands.
//! - A device that logs in itself: anything outside `homecore/`.
//!
//! See `claude-notes/plans/plugin_identity.md` §3–§4.

use hc_types::device_id::{instance_of, DEVICE_WRITES};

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

/// May `who` publish to `topic` / subscribe to the filter `topic`?
pub fn may(who: &Who, topic: &str, use_: TopicUse) -> bool {
    // A topic to publish to has no wildcards.
    if use_ == TopicUse::Publish && topic.contains(['+', '#']) {
        return false;
    }
    match who {
        Who::Anyone => true,
        Who::Nobody => false,
        Who::DeviceLogin => !in_homecore(topic),
        Who::Plugin(me) => plugin_may(me, topic, use_),
    }
}

/// [`may`], or the plugin owns the topic's branch outside `homecore/`
/// (`espresense/…` for the ESPresense plugin): anything in it but a publish
/// to a wildcard.
pub fn may_owning(
    who: &Who,
    owners: &std::collections::BTreeMap<String, String>,
    topic: &str,
    use_: TopicUse,
) -> bool {
    if may(who, topic, use_) {
        return true;
    }
    let wild = use_ == TopicUse::Publish && topic.contains(['+', '#']);
    matches!(who, Who::Plugin(me) if !wild && owns(owners, me, topic))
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

fn plugin_may(me: &str, topic: &str, use_: TopicUse) -> bool {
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
            TopicUse::Publish => may_write_device(me, rest),
            TopicUse::Subscribe => may_read_devices(me, rest),
        },
        _ => false,
    }
}

/// A publish under `homecore/devices/`: `rest` is what follows. Only in its
/// own branch, `<instance>/<local>/<write>`.
fn may_write_device(me: &str, rest: &[&str]) -> bool {
    rest.len() >= 3 && rest[0] == instance_of(me) && is_write(&rest[2..])
}

fn is_write(suffix: &[&str]) -> bool {
    let joined = suffix.join("/");
    DEVICE_WRITES.contains(&joined.as_str())
}

/// A subscription under `homecore/devices/`: reading any device is fine;
/// a filter that could deliver a command (`<instance>/<local>/cmd`) must be
/// in this plugin's own branch.
fn may_read_devices(me: &str, rest: &[&str]) -> bool {
    if rest.is_empty() {
        return false;
    }
    // Whether this filter could deliver some command topic.
    let reaches_cmd = match rest {
        _ if rest.contains(&"#") => true,
        [_, _, last] => *last == "cmd" || *last == "+",
        _ => false,
    };
    !reaches_cmd || rest[0] == instance_of(me)
}

/// How long who a login is, and which plugins there are, are kept before
/// being looked up again: the broker asks on every message.
const REMEMBER: std::time::Duration = std::time::Duration::from_secs(10);
/// How often [`TopicGate::refresh_now`] should run, off the broker's thread,
/// so the broker never waits on the lookups: well inside [`REMEMBER`].
pub const REFRESH_EVERY: std::time::Duration = std::time::Duration::from_secs(5);
/// A refusal of the same login and topic is logged once in this long.
const LOG_AGAIN: std::time::Duration = std::time::Duration::from_secs(600);
/// A refusal reads everything again first, at most this often: a plugin
/// installed a moment ago subscribes before the next refresh would see it.
const RECHECK_EVERY: std::time::Duration = std::time::Duration::from_secs(2);

/// The check the embedded broker asks on every publish, subscription and
/// will of a login core made (plugins, runtimes, device logins).
pub struct TopicGate {
    logins: crate::plugin_runtimes::BrokerLogins,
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
    /// Topic branches outside `homecore/` and the plugin that owns each.
    owners: std::collections::BTreeMap<String, String>,
    /// When a refusal last read everything again.
    rechecked: Option<std::time::Instant>,
    logged: std::collections::HashMap<(String, String), std::time::Instant>,
}

impl TopicGate {
    pub fn new(
        logins: crate::plugin_runtimes::BrokerLogins,
        bus: Option<hc_core::EventBus>,
    ) -> Self {
        Self {
            logins,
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
        let mut ok = may_owning(&who, &memo.owners, topic, use_);
        if !ok && memo.rechecked.is_none_or(|at| at.elapsed() > RECHECK_EVERY) {
            memo.rechecked = Some(std::time::Instant::now());
            // Only this login is looked at again; the others keep what the
            // last refresh found.
            memo.plugins = self.load();
            memo.owners = self.logins.branch_owners();
            let who = self.classify(user, &memo.plugins);
            memo.who.insert(user.to_string(), who.clone());
            ok = may_owning(&who, &memo.owners, topic, use_);
        }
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
                    "Broker refused login {user} {use_:?} on {topic}: that topic is not this \
                     login's (another plugin's device, or outside what it may use). If it should \
                     be, check which plugin owns the device"
                );
                if let Some(bus) = &self.bus {
                    let owner = refused_owner(user, topic, &memo.plugins).or_else(|| {
                        memo.owners
                            .get(branch_of(topic))
                            .filter(|o| *o != user)
                            .cloned()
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
        let plugins = self.load();
        let owners = self.logins.branch_owners();
        let who = known
            .into_iter()
            .map(|user| {
                let w = self.classify(&user, &plugins);
                (user, w)
            })
            .collect();
        let mut memo = self.memo.lock().unwrap_or_else(|e| e.into_inner());
        memo.plugins = plugins;
        memo.owners = owners;
        memo.who = who;
        memo.at = Some(std::time::Instant::now());
    }

    fn refresh(&self, memo: &mut Memo) {
        let plugins = self.load();
        memo.plugins = plugins;
        memo.owners = self.logins.branch_owners();
        memo.who.clear();
        memo.at = Some(std::time::Instant::now());
    }

    /// Which plugins there are. A source that can't be
    /// read is said once when it starts failing (and again when it recovers):
    /// its plugins are left out meanwhile, so their logins may be refused.
    fn load(&self) -> std::collections::HashSet<String> {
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
                        "Broker topic checks can't list the plugins' config files in {} ({e}); \
                         those plugins' logins may be refused topics until they can be read",
                        self.logins.config_plugins_dir.display()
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
                        "Broker topic checks can't read the plugin runtimes ({e:#}); plugins on \
                         runtimes may be refused topics until they can be read"
                    );
                }
            }
        }
        if !failed && self.load_failed.swap(false, Ordering::Relaxed) {
            tracing::info!(
                "Broker topic checks can read the plugins' config files and runtimes again; \
                 their logins are checked as usual"
            );
        }
        plugins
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
/// whose branch it is in (`homecore/devices/hue/…` → `plugin.hue`), or core
/// for its own. `None` when it is no one's, or the login's own.
fn refused_owner(
    user: &str,
    topic: &str,
    plugins: &std::collections::HashSet<String>,
) -> Option<String> {
    let instance = topic.strip_prefix("homecore/devices/")?.split('/').next()?;
    let owner = if instance == "core" {
        Some("core".to_string())
    } else {
        plugins
            .iter()
            .filter(|p| instance_of(p) == instance)
            .min()
            .cloned()
    };
    owner.filter(|o| o != user)
}

// ---------------------------------------------------------------------------
// Topic branches a plugin owns outside `homecore/`
// ---------------------------------------------------------------------------

/// A branch a plugin may own: one level, `[a-z0-9_-]{1,32}`, never
/// `homecore` (nor `$…`, `+`, `#`, which the characters already rule out).
pub fn valid_branch(b: &str) -> bool {
    (1..=32).contains(&b.len())
        && b != "homecore"
        && b.bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'_' || c == b'-')
}

/// Every branch a package names must be one it may own.
pub fn check_branches(branches: &[String]) -> anyhow::Result<()> {
    if let Some(b) = branches.iter().find(|b| !valid_branch(b)) {
        anyhow::bail!(
            "plugin.toml: `topics` {b:?} is not a topic branch (one level of a-z, 0-9, _ or -, \
             not homecore)"
        );
    }
    Ok(())
}

/// The branches a plugin has when it is installed as `id`: the package's own
/// for the package itself, and for a copy each with the copy's mark
/// (`zigbee2mqtt` → `zigbee2mqtt-2` for `plugin.zigbee-2`), so every copy has
/// its own. The mark is what the copy's instance adds to the package's
/// (`zigbee-2` → `-2`), or the whole instance when it shares no start.
/// Refused when a marked branch is no longer a valid one (too long).
pub fn copy_branches(package: &str, id: &str, branches: &[String]) -> anyhow::Result<Vec<String>> {
    check_branches(branches)?;
    if id == package {
        return Ok(branches.to_vec());
    }
    let base = instance_of(package).replace('_', "-");
    let instance = instance_of(id);
    let mark = match instance.strip_prefix(base.as_str()) {
        Some(rest) if rest.starts_with('-') && rest.len() > 1 => rest.to_string(),
        _ => format!("-{instance}"),
    };
    branches
        .iter()
        .map(|b| {
            let own = format!("{b}{mark}");
            if valid_branch(&own) {
                Ok(own)
            } else {
                anyhow::bail!(
                    "{id} would need the MQTT topics {own}/, which is not a valid branch \
                     (at most 32 characters); install it under a shorter name"
                )
            }
        })
        .collect()
}

/// Who owns each branch, from the plugins in order: the first to name one
/// has it (an install claiming one already had is refused before this).
pub fn branch_owners<'a>(
    plugins: impl IntoIterator<Item = (&'a str, &'a [String])>,
) -> std::collections::BTreeMap<String, String> {
    let mut owners = std::collections::BTreeMap::new();
    for (id, branches) in plugins {
        for b in branches.iter().filter(|b| valid_branch(b)) {
            owners.entry(b.clone()).or_insert_with(|| id.to_string());
        }
    }
    owners
}

/// The branch a topic or filter is in (`espresense/rooms/x` → `espresense`),
/// a shared subscription judged by its filter.
fn branch_of(topic: &str) -> &str {
    let topic = match topic.strip_prefix("$share/") {
        Some(rest) => rest.split_once('/').map(|(_, f)| f).unwrap_or(""),
        None => topic,
    };
    topic.split('/').next().unwrap_or_default()
}

/// May plugin `me` use `topic` as the owner of its branch?
pub fn owns(owners: &std::collections::BTreeMap<String, String>, me: &str, topic: &str) -> bool {
    owners.get(branch_of(topic)).is_some_and(|o| o == me)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hue_may(topic: &str, use_: TopicUse) -> bool {
        may(&Who::Plugin("plugin.hue".into()), topic, use_)
    }

    use TopicUse::{Publish as P, Subscribe as S};

    /// A plugin that owns a branch outside homecore/ (ESPresense's
    /// `espresense/`) uses all of it; no other plugin can.
    #[test]
    fn a_plugin_owns_its_branch_outside_homecore() {
        let owners = branch_owners([
            ("plugin.espresense", &["espresense".to_string()][..]),
            (
                "plugin.other",
                &["espresense".to_string(), "zigbee2mqtt".to_string()][..],
            ),
        ]);
        assert_eq!(owners["espresense"], "plugin.espresense", "first has it");
        assert_eq!(owners["zigbee2mqtt"], "plugin.other");
        let esp = Who::Plugin("plugin.espresense".into());
        let other = Who::Plugin("plugin.hue".into());
        let ok = |w: &Who, t: &str, u| may_owning(w, &owners, t, u);
        assert!(ok(&esp, "espresense/#", S));
        assert!(ok(&esp, "espresense/rooms/kitchen/restart/set", P));
        assert!(ok(&esp, "espresense/rooms/*/absorption/set", P));
        assert!(ok(&esp, "$share/g/espresense/devices/#", S));
        assert!(
            !ok(&esp, "espresense/rooms/+/set", P),
            "no wildcard publish"
        );
        assert!(!ok(&esp, "zigbee2mqtt/#", S), "someone else's");
        assert!(!ok(&esp, "#", S));
        assert!(!ok(&esp, "+/rooms/#", S));
        assert!(!ok(&other, "espresense/#", S));
        assert!(!ok(&other, "espresense/rooms/x/restart/set", P));
        // Its homecore/ rules are unchanged.
        assert!(ok(&esp, "homecore/devices/espresense/x/state", P));
        assert!(!ok(&esp, "homecore/devices/hue/x/state", P));
        // A device login still uses anything outside homecore/.
        assert!(ok(&Who::DeviceLogin, "espresense/rooms/kitchen/status", P));
    }

    #[test]
    fn a_branch_is_one_plain_level() {
        for good in ["espresense", "zigbee2mqtt", "shelly_1", "a-b"] {
            assert!(valid_branch(good), "{good}");
        }
        for bad in [
            "",
            "homecore",
            "Esp",
            "esp/x",
            "#",
            "+",
            "$SYS",
            "a b",
            &"x".repeat(33),
        ] {
            assert!(!valid_branch(bad), "{bad}");
        }
        assert!(check_branches(&["espresense".into()]).is_ok());
        assert!(check_branches(&["homecore".into()]).is_err());
        // An invalid one owns nothing.
        assert!(branch_owners([("plugin.x", &["#".to_string()][..])]).is_empty());
    }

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
    fn a_plugin_writes_in_its_own_branch_only() {
        assert!(hue_may("homecore/devices/hue/x/state", P));
        assert!(hue_may("homecore/devices/hue/x/state/partial", P));
        assert!(hue_may("homecore/devices/hue/x/cmd/result", P));
        assert!(!hue_may("homecore/devices/wled/x/state", P));
        assert!(!hue_may("homecore/devices/core/mode_night/state", P));
        assert!(
            !hue_may("homecore/devices/hue/x/cmd", P),
            "commands are core's"
        );
        assert!(!hue_may("homecore/devices/hue/+/state", P));
        // The flat shape of before instances is gone, its own ids included.
        assert!(!hue_may("homecore/devices/hue_1/state", P));
        assert!(!hue_may("homecore/devices/hue.y/state", P));
        assert!(!hue_may("homecore/devices/hue/state", P));
    }

    #[test]
    fn a_plugin_reads_any_state_but_only_its_own_commands() {
        assert!(hue_may("homecore/devices/+/+/state", S));
        assert!(hue_may("homecore/devices/+/+/state/partial", S));
        assert!(hue_may("homecore/devices/wled/x/state", S));
        assert!(hue_may("homecore/devices/+/+/availability", S));
        assert!(hue_may("homecore/devices/hue/+/cmd", S));
        assert!(hue_may("homecore/devices/hue/x/cmd", S));
        assert!(hue_may("homecore/devices/hue/#", S));
        assert!(hue_may("homecore/devices/hue/+/+", S));
        assert!(!hue_may("homecore/devices/wled/x/cmd", S));
        assert!(!hue_may("homecore/devices/wled/+/cmd", S));
        assert!(!hue_may("homecore/devices/+/+/cmd", S));
        assert!(!hue_may("homecore/devices/+/+/+", S));
        assert!(!hue_may("homecore/devices/wled/#", S));
        assert!(!hue_may("homecore/devices/#", S));
        assert!(!hue_may("$share/g/homecore/devices/+/+/cmd", S));
        assert!(hue_may("homecore/devices/wled/x/cmd/result", S));
        assert!(hue_may("$share/g/homecore/devices/+/+/state", S));
    }

    /// The `refused` alert names the plugin whose devices the topic is.
    #[test]
    fn a_refusal_names_the_owning_plugin() {
        let plugins: std::collections::HashSet<String> =
            ["plugin.hue".to_string(), "plugin.wled".to_string()].into();
        let owner = |topic: &str| refused_owner("plugin.wled", topic, &plugins);
        assert_eq!(
            owner("homecore/devices/hue/x/state").as_deref(),
            Some("plugin.hue")
        );
        assert_eq!(
            owner("homecore/devices/hue/+/cmd").as_deref(),
            Some("plugin.hue")
        );
        assert_eq!(
            owner("homecore/devices/core/mode_night/state").as_deref(),
            Some("core")
        );
        assert_eq!(owner("homecore/devices/wled/x/cmd"), None, "its own");
        assert_eq!(owner("homecore/devices/nobody/x/state"), None);
        assert_eq!(owner("homecore/plugins/plugin.hue/register"), None);
    }

    #[test]
    fn a_device_login_stays_outside_homecore() {
        let dev = Who::DeviceLogin;
        assert!(may(&dev, "stat/plug/POWER", P));
        assert!(may(&dev, "cmnd/plug/#", S));
        assert!(!may(&dev, "homecore/devices/hue/x/state", P));
        assert!(!may(&dev, "#", S));
        assert!(!may(&dev, "+/devices/x", S));
        assert!(!may(&dev, "$share/g/homecore/#", S));
    }

    #[test]
    fn homecore_and_hand_configured_clients_are_unchanged() {
        assert!(may(&Who::Anyone, "#", S));
        assert!(may(&Who::Anyone, "homecore/devices/wled/x/cmd", P));
        assert!(!may(&Who::Nobody, "stat/x", P));
    }

    /// The refresh off the broker's thread picks up a newly installed plugin
    /// at once, and keeps who the logins already seen are, so the broker
    /// finds them in memory instead of looking them up again.
    #[test]
    fn a_refresh_finds_new_plugins_and_keeps_known_logins() {
        let dir = tempfile::tempdir().unwrap();
        let db = std::sync::Arc::new(redb::Database::create(dir.path().join("t.redb")).unwrap());
        let plugins_dir = dir.path().join("plugins");
        std::fs::create_dir_all(&plugins_dir).unwrap();
        std::fs::write(plugins_dir.join("plugin.hue.toml"), "").unwrap();
        let gate = TopicGate::new(
            crate::plugin_runtimes::BrokerLogins {
                listed_topics: Vec::new(),
                runtimes: std::sync::Arc::new(hc_state::PluginRuntimeStore::new(db).unwrap()),
                config_plugins_dir: plugins_dir.clone(),
                listed: vec![],
                devices: None,
            },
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

    /// A plugin installed a moment ago, before the next refresh, isn't
    /// refused: a refusal looks again first.
    #[test]
    fn a_refusal_looks_again_before_refusing() {
        let dir = tempfile::tempdir().unwrap();
        let db = std::sync::Arc::new(redb::Database::create(dir.path().join("t.redb")).unwrap());
        let plugins_dir = dir.path().join("plugins");
        std::fs::create_dir_all(&plugins_dir).unwrap();
        std::fs::write(plugins_dir.join("plugin.hue.toml"), "").unwrap();
        let gate = TopicGate::new(
            crate::plugin_runtimes::BrokerLogins {
                listed_topics: Vec::new(),
                runtimes: std::sync::Arc::new(hc_state::PluginRuntimeStore::new(db).unwrap()),
                config_plugins_dir: plugins_dir.clone(),
                listed: vec![],
                devices: None,
            },
            None,
        );
        assert!(gate.allows(
            "plugin.hue",
            "homecore/devices/hue/l/state",
            TopicUse::Publish
        ));
        std::fs::write(plugins_dir.join("plugin.wled.toml"), "").unwrap();
        assert!(gate.allows(
            "plugin.wled",
            "homecore/devices/wled/s/state",
            TopicUse::Publish
        ));
        assert!(!gate.allows(
            "plugin.wled",
            "homecore/devices/hue/l/state",
            TopicUse::Publish
        ));
    }
    #[test]
    fn a_copy_owns_its_own_branches() {
        let b = vec!["zigbee2mqtt".to_string()];
        assert_eq!(
            copy_branches("plugin.zigbee", "plugin.zigbee", &b).unwrap(),
            b
        );
        assert_eq!(
            copy_branches("plugin.zigbee", "plugin.zigbee-2", &b).unwrap(),
            vec!["zigbee2mqtt-2"]
        );
        // A copy named by hand, sharing no start with the package.
        assert_eq!(
            copy_branches("plugin.zigbee", "plugin.barn", &b).unwrap(),
            vec!["zigbee2mqtt-barn"]
        );
        assert_eq!(
            copy_branches(
                "plugin.hello_node",
                "plugin.hello-node-3",
                &["hello".to_string()]
            )
            .unwrap(),
            vec!["hello-3"]
        );
        // Nothing to mark.
        assert!(copy_branches("plugin.hue", "plugin.hue-2", &[])
            .unwrap()
            .is_empty());
        // Too long once marked, and a branch that was never one.
        let long = vec!["a".repeat(31)];
        assert!(copy_branches("plugin.x", "plugin.x-2", &long).is_err());
        assert!(copy_branches("plugin.x", "plugin.x", &["homecore".to_string()]).is_err());
    }
}
