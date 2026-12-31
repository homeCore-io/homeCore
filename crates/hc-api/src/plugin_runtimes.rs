//! Plugin runtimes: the logic behind adding one and letting it log in.
//!
//! An admin adds a runtime in homeCore, which makes its login on the spot and
//! hands back a connection key once. Nothing asks to join and nothing waits for
//! approval: the runtime is a container the operator runs themselves, and adding
//! it here is the approval.
//!
//! This module is decisions and checks only, with no HTTP. See
//! `docs/pluginRuntimesPlan.md`.

use anyhow::{anyhow, bail, Context, Result};
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// The oldest runtime host this homeCore works with. 0.2.3 is the first that
/// runs plugins on the interpreter they are placed with; an older image brings
/// its own Python, and its hello is refused with what to do about it.
/// Raise it when core needs something a runtime only does from a later version.
pub const MIN_HOST_VERSION: &str = "0.2.3";

/// The oldest runtime host a source's plugin is placed on: the first that
/// unpacks a source's package strictly, runs it only on the interpreter
/// homeCore names, allows it what homeCore lists and not what its package
/// says, runs its install steps contained, and reports what containment is
/// in force.
pub const SOURCE_MIN_HOST_VERSION: &str = "0.2.13";

/// Why this runtime is not given a source's plugin, when it is not: its host
/// is older than [`SOURCE_MIN_HOST_VERSION`], or has not said its version
/// (it has never connected). The sentence names the runtime, its version,
/// what is needed and how to get it.
pub fn too_old_for_sources(name: &str, host_version: Option<&str>) -> Option<String> {
    let update = format!(
        "Plugins from a source need version {SOURCE_MIN_HOST_VERSION} or later, which keeps them \
         to their own folder and installs nothing homeCore did not check. Update it: pull the \
         newer image and restart its container"
    );
    match host_version {
        None => Some(format!(
            "{name} has not said which version it is (it has not connected yet). {update}, \
             then try again"
        )),
        Some(v)
            if crate::registry::compare_versions(v, SOURCE_MIN_HOST_VERSION)
                == std::cmp::Ordering::Less =>
        {
            Some(format!(
                "{name} is version {v}. {update}, then install this"
            ))
        }
        Some(_) => None,
    }
}

/// True when a runtime reported a host older than [`MIN_HOST_VERSION`]. A
/// runtime that has not reported one yet is not called outdated.
pub fn is_outdated(host_version: Option<&str>) -> bool {
    host_version.is_some_and(|v| {
        crate::registry::compare_versions(v, MIN_HOST_VERSION) == std::cmp::Ordering::Less
    })
}

/// A new runtime id: `rt-` and eight hex digits.
pub fn new_runtime_id() -> Result<String> {
    let mut raw = [0u8; 4];
    getrandom::fill(&mut raw).map_err(|e| anyhow!("OS RNG unavailable: {e}"))?;
    Ok(format!("rt-{}", hex::encode(raw)))
}

/// The plugin id a runtime registers under, which is also its broker username.
///
/// Derived from the kind and the id so it is stable and legible in a plugin
/// list: `plugin.python-rt4f2a9c17`.
pub fn plugin_id_for(kind: &str, runtime_id: &str) -> Result<String> {
    let kind = kind.trim().to_lowercase();
    if kind.is_empty() || !kind.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
        bail!("runtime kind must be alphanumeric");
    }
    let short: String = runtime_id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect();
    if short.is_empty() {
        bail!("runtime_id has no usable characters");
    }
    Ok(format!("plugin.{kind}-{short}"))
}

/// Mint the MQTT password a plugin placed on a runtime connects with.
///
/// Same shape as the credential `plugin_install` mints for a binary plugin.
pub fn mint_mqtt_password() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

/// The address the admin gave for reaching homeCore, checked and tidied.
///
/// It goes into the key verbatim, so a typo here is a runtime that cannot
/// connect. Better to refuse it while the admin is still looking at the form.
pub fn check_homecore_url(url: &str) -> Result<String> {
    let url = url.trim().trim_end_matches('/');
    let parsed = reqwest::Url::parse(url).with_context(|| {
        format!("{url} is not an address; write it like http://homecore.local:8080")
    })?;
    if parsed.scheme() != "http" && parsed.scheme() != "https" {
        bail!("the address must start with http:// or https://");
    }
    if parsed.host_str().is_none_or(str::is_empty) {
        bail!("the address needs a host name or IP");
    }
    Ok(url.to_string())
}

fn bare(host: &str) -> &str {
    host.trim().trim_start_matches('[').trim_end_matches(']')
}

fn is_unspecified(host: &str) -> bool {
    let h = bare(host);
    h.is_empty() || h.parse::<IpAddr>().is_ok_and(|ip| ip.is_unspecified())
}

/// True when the broker answers only on homeCore's own machine.
pub fn is_loopback(host: &str) -> bool {
    let h = bare(host);
    h.eq_ignore_ascii_case("localhost") || h.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

/// The broker host a runtime should dial, for the key.
///
/// `broker_host` is what core knows: the embedded broker's listen address, or
/// an external broker's address. A listen address like `0.0.0.0` names no
/// machine, and loopback only works from homeCore's own network, so in both
/// cases the runtime dials the host it reaches homeCore at. Any other address
/// is a real one and is used as it is.
pub fn broker_host_for_key(broker_host: &str, homecore_url: &str) -> String {
    if is_unspecified(broker_host) || is_loopback(broker_host) {
        reqwest::Url::parse(homecore_url)
            .ok()
            .and_then(|u| u.host_str().map(|h| bare(h).to_string()))
            .unwrap_or_else(|| bare(broker_host).to_string())
    } else {
        bare(broker_host).to_string()
    }
}

/// Open the embedded broker to the network, in the text of `homecore.toml`.
///
/// Sets `[broker].host = "0.0.0.0"` and, when no `[[broker.clients]]` exist,
/// adds one for core itself with a new password: core refuses to start a
/// network broker with no logins, and once there are logins core's own client
/// needs one. Comments and everything else in the file are kept. Returns the
/// new text; the caller writes it and the change takes a restart.
pub fn open_broker_in_config(text: &str) -> Result<String> {
    let mut doc: toml_edit::DocumentMut = text.parse().context("homecore.toml does not parse")?;
    if doc.get("broker").is_none() {
        doc["broker"] = toml_edit::table();
    }
    let broker = doc["broker"]
        .as_table_mut()
        .ok_or_else(|| anyhow!("[broker] in homecore.toml is not a table"))?;
    broker["host"] = toml_edit::value("0.0.0.0");

    let has_clients = broker
        .get("clients")
        .and_then(|c| c.as_array_of_tables())
        .is_some_and(|a| !a.is_empty());
    if !has_clients {
        let mut client = toml_edit::Table::new();
        client["id"] = toml_edit::value("internal.core");
        client["password"] = toml_edit::value(mint_mqtt_password());
        client["allow_pub"] = toml_edit::value(toml_edit::Array::from_iter(["homecore/#"]));
        client["allow_sub"] = toml_edit::value(toml_edit::Array::from_iter(["homecore/#"]));
        let mut clients = toml_edit::ArrayOfTables::new();
        clients.push(client);
        broker.insert("clients", toml_edit::Item::ArrayOfTables(clients));
    }
    Ok(doc.to_string())
}

/// Held across every change to a runtime's record, so a change that reads
/// the record first ([`check_in`]) sees the latest one and nothing lands
/// between its read and its write. homeCore is the only process with the
/// database open, so this is as good as one transaction.
static RUNTIME_RECORDS: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn runtime_records() -> std::sync::MutexGuard<'static, ()> {
    // Nothing is kept behind the lock, so one a panic poisoned is still good.
    RUNTIME_RECORDS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Save a runtime's whole record: a new runtime, or a new key for one.
pub fn put_record(
    store: &hc_state::PluginRuntimeStore,
    record: &hc_state::RuntimeRecord,
) -> Result<()> {
    let _held = runtime_records();
    store.upsert(record)
}

/// Change a runtime's record as it is now (its name, its limit). The record
/// as saved, or `None` when there is no such runtime.
///
/// A change used to write back the whole record it had read, so a rename
/// that crossed a key reset put the old key back.
pub fn change_record(
    store: &hc_state::PluginRuntimeStore,
    runtime_id: &str,
    change: impl FnOnce(&mut hc_state::RuntimeRecord),
) -> Result<Option<hc_state::RuntimeRecord>> {
    let _held = runtime_records();
    let Some(mut now) = store.get(runtime_id)? else {
        return Ok(None);
    };
    change(&mut now);
    store.upsert(&now)?;
    Ok(Some(now))
}

/// Remove a runtime's record, which ends its key. Whether there was one.
pub fn delete_record(store: &hc_state::PluginRuntimeStore, runtime_id: &str) -> Result<bool> {
    let _held = runtime_records();
    store.delete(runtime_id)
}

/// Record what a runtime said when it checked in. `seen` is the record its
/// key was checked against; `report` sets the check-in fields on the record
/// as it is now. The record as saved, or `None` when nothing was written: the
/// runtime was removed, or its key reset, since `seen` was read.
///
/// A check-in used to write back the whole record it had read when the
/// request arrived. A runtime checks in every few seconds, so one that was
/// removed or had its key reset in that moment came back: the removed runtime
/// reappeared with a working key, or the old key outlived its reset.
pub fn check_in(
    store: &hc_state::PluginRuntimeStore,
    seen: &hc_state::RuntimeRecord,
    report: impl FnOnce(&mut hc_state::RuntimeRecord),
) -> Result<Option<hc_state::RuntimeRecord>> {
    let _held = runtime_records();
    let Some(mut now) = store.get(&seen.runtime_id)? else {
        return Ok(None);
    };
    if now.key_hash != seen.key_hash {
        return Ok(None);
    }
    report(&mut now);
    store.upsert(&now)?;
    Ok(Some(now))
}

/// Every login core makes, checked when someone connects to the broker.
///
/// Two kinds, both answered from what is true now, so a login works the moment
/// it is made and stops when it is removed:
///
/// - a runtime, by its plugin id and its one secret (hashed in the store);
/// - a plugin core installed or placed on a runtime, by the `[homecore]`
///   `password` in its config file. That file is where core wrote the password
///   when it made it, and deleting the plugin deletes the file.
#[derive(Clone)]
pub struct BrokerLogins {
    pub runtimes: Arc<hc_state::PluginRuntimeStore>,
    /// `config/plugins`, where core keeps the config of plugins it installs or
    /// places.
    pub config_plugins_dir: PathBuf,
    /// The install root (`plugins`), where each installed plugin keeps its
    /// own folder and, in it, its config. `None`: only `config/plugins`.
    pub plugins_dir: Option<PathBuf>,
    /// Plugins listed in `homecore.toml` with their own config path.
    pub listed: Vec<(String, PathBuf)>,
    /// Topic branches outside `homecore/` that plugins listed in
    /// homecore.toml own (`[[plugins]] topics`).
    pub listed_topics: Vec<(String, Vec<String>)>,
    /// Devices that log in themselves (Settings › Devices over MQTT).
    pub devices: Option<Arc<crate::mqtt_logins::DeviceLogins>>,
}

impl BrokerLogins {
    /// Which plugin owns each topic branch outside `homecore/`: those listed
    /// in homecore.toml first, then the installed ones (their records, which
    /// core writes). Read again each time: installs come and go.
    pub fn branch_owners(&self) -> std::collections::BTreeMap<String, String> {
        let store =
            crate::managed_plugins::ManagedPluginStore::load(self.config_plugins_dir.clone());
        let records = store.records();
        // A store that cannot be read gives its plugins no branch for now,
        // which refuses their topics rather than opening anyone else's.
        let placed = self.runtimes.all_placements().unwrap_or_else(|e| {
            tracing::warn!(error = %e,
                "Could not read which plugins are placed on runtimes ({e}); their own MQTT \
                 topic branches are refused until the store reads again");
            Vec::new()
        });
        crate::topic_access::branch_owners(
            self.listed_topics
                .iter()
                .map(|(id, t)| (id.as_str(), t.as_slice()))
                .chain(records.iter().map(|r| (r.id.as_str(), r.topics.as_slice())))
                .chain(
                    placed
                        .iter()
                        .map(|p| (p.plugin_id.as_str(), p.topics.as_slice())),
                ),
        )
    }

    /// The branches `id` owns.
    pub fn branches_of(&self, id: &str) -> Vec<String> {
        self.branch_owners()
            .into_iter()
            .filter(|(_, o)| o == id)
            .map(|(b, _)| b)
            .collect()
    }

    /// A login by its user and password, with the client id it connects as
    /// taken to be the user's.
    pub fn accepts(&self, user: &str, pass: &str) -> bool {
        self.accepts_as(user, user, pass)
    }

    /// A login by its user and password, connecting as `client_id`.
    pub fn accepts_as(&self, client_id: &str, user: &str, pass: &str) -> bool {
        if pass.is_empty() {
            return false;
        }
        // No login takes another one's client id (or core's): the broker
        // drops whoever holds an id when another connects with it.
        if client_id != user
            && (self.is_installed(client_id)
                || client_id.starts_with("internal.")
                || client_id.starts_with("core."))
        {
            tracing::warn!(
                user,
                client_id,
                "Refused broker login {user}: it connected as client id {client_id}, which \
                 belongs to homeCore or an installed plugin (the broker would drop that client). \
                 Connect with the login's own client id"
            );
            return false;
        }
        if let Ok(Some(rt)) = self.runtimes.by_plugin_id(user) {
            return crate::plugin_runtime_handlers::verified(&rt.runtime_id, pass, &rt.key_hash);
        }
        // A device login made before a plugin took its name gives way to the plugin.
        if let Some(devices) = self
            .devices
            .as_ref()
            .filter(|d| d.has(user) && !self.is_reserved_client_id(user))
        {
            // A device takes no client id of homeCore's or a plugin's: the
            // broker drops whoever holds an id when another connects with it.
            if self.is_reserved_client_id(client_id) {
                tracing::warn!(
                    user,
                    client_id,
                    "Refused device login {user}: it connected as client id {client_id}, \
                     which belongs to homeCore or a plugin (the broker would drop that client). \
                     Give the device another client id"
                );
                return false;
            }
            let ok = devices.accepts(user, pass);
            if ok {
                devices.connected_as(user, client_id);
            }
            return ok;
        }
        match self.config_for(user) {
            Some(path) => {
                password_in(&path).is_some_and(|p| same_bytes(p.as_bytes(), pass.as_bytes()))
            }
            None => false,
        }
    }

    /// A plugin an admin set up: listed in homecore.toml, a runtime, or given
    /// a config file (an install, or a placement on a runtime). Unlike
    /// [`Self::is_reserved_client_id`], a name merely shaped like a plugin's
    /// (`plugin.anything`) is not one.
    pub fn is_installed(&self, id: &str) -> bool {
        self.listed.iter().any(|(l, _)| l == id)
            || matches!(self.runtimes.by_plugin_id(id), Ok(Some(_)))
            || self.config_for(id).is_some_and(|p| p.exists())
    }

    /// A client id homeCore or one of its plugins connects as.
    pub fn is_reserved_client_id(&self, id: &str) -> bool {
        ["plugin.", "internal.", "core."]
            .iter()
            .any(|p| id.starts_with(p))
            || self.listed.iter().any(|(l, _)| l == id)
            || matches!(self.runtimes.by_plugin_id(id), Ok(Some(_)))
            || self.config_for(id).is_some_and(|p| p.exists())
    }

    /// Every plugin login [`Self::accepts`] takes by its config file: the
    /// plugins listed in homecore.toml and those in `config/plugins`, with
    /// their passwords. For an external broker, which must be told them.
    pub fn plugin_passwords(&self) -> Vec<(String, String)> {
        let mut found: Vec<(String, String)> = self
            .listed
            .iter()
            .filter_map(|(id, path)| password_in(path).map(|p| (id.clone(), p)))
            .collect();
        // Each installed plugin's own folder, and `config/plugins`.
        let files = self.config_store().all().unwrap_or_else(|e| {
            tracing::warn!(
                dir = %self.config_plugins_dir.display(),
                error = %e,
                "Could not list the plugins' config files in {} and the plugins' own folders \
                 ({e}); plugins not listed in homecore.toml get no broker login from this \
                 pass, and the next one tries again",
                self.config_plugins_dir.display()
            );
            Vec::new()
        });
        let in_dir = files.into_iter().filter_map(|(id, path)| {
            // The same file `accepts` would read for that name, and no other.
            (self.config_for(&id).as_deref() == Some(path.as_path()))
                .then(|| password_in(&path).map(|p| (id, p)))
                .flatten()
        });
        for (id, p) in in_dir {
            if !found.iter().any(|(f, _)| f == &id) {
                found.push((id, p));
            }
        }
        found.sort();
        found
    }

    fn config_for(&self, plugin_id: &str) -> Option<PathBuf> {
        if let Some((_, path)) = self.listed.iter().find(|(id, _)| id == plugin_id) {
            return Some(path.clone());
        }
        // The username arrives from the network: it may name a file in
        // config/plugins and nothing else.
        let safe = !plugin_id.is_empty()
            && plugin_id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
            && !plugin_id.starts_with('.');
        // Its own folder when it has one, `config/plugins` otherwise.
        safe.then(|| self.config_store().path_for(plugin_id))
    }

    /// Where plugin config files are found, as of now.
    pub fn config_store(&self) -> crate::PluginConfigStore {
        let store = crate::PluginConfigStore::new(self.config_plugins_dir.clone());
        match &self.plugins_dir {
            Some(dir) => store.with_plugin_folders(dir.clone()),
            None => store,
        }
    }
}

/// Constant-time equality, so a refused login says nothing about how close it was.
fn same_bytes(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// The `[homecore] password` in a plugin's config, if it has one.
fn password_in(path: &Path) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    let doc: toml::Value = toml::from_str(&text).ok()?;
    doc.get("homecore")?
        .get("password")?
        .as_str()
        .filter(|p| !p.is_empty())
        .map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_source_s_plugin_needs_a_host_that_holds_it_to_the_rules() {
        let old = too_old_for_sources("Node upstairs", Some("0.2.12")).expect("refused");
        assert!(old.starts_with("Node upstairs is version 0.2.12."), "{old}");
        assert!(old.contains("need version 0.2.13 or later"), "{old}");
        assert!(
            old.contains("pull the newer image and restart its container"),
            "{old}"
        );
        let silent = too_old_for_sources("Node upstairs", None).expect("refused");
        assert!(
            silent.contains("has not said which version it is"),
            "{silent}"
        );
        assert_eq!(too_old_for_sources("Node upstairs", Some("0.2.13")), None);
        assert_eq!(too_old_for_sources("Node upstairs", Some("0.10.0")), None);
    }

    #[test]
    fn an_older_host_is_outdated_and_an_unknown_one_is_not() {
        assert!(is_outdated(Some("0.1.0")));
        assert!(is_outdated(Some("0.2.2")));
        assert!(!is_outdated(Some("0.2.3")));
        assert!(!is_outdated(Some("0.10.0")));
        assert!(!is_outdated(None));
    }

    #[test]
    fn a_runtime_id_and_its_plugin_id() {
        let id = new_runtime_id().unwrap();
        assert!(id.starts_with("rt-") && id.len() == 11, "{id}");
        assert_eq!(
            plugin_id_for("python", "rt-4f2a9c17").unwrap(),
            "plugin.python-rt4f2a9c17"
        );
    }

    #[test]
    fn a_hostile_kind_cannot_forge_a_plugin_id() {
        assert!(plugin_id_for("python/../hue", "rt-abc").is_err());
        assert!(plugin_id_for("", "rt-abc").is_err());
    }

    #[test]
    fn the_homecore_address_is_checked_before_it_goes_in_a_key() {
        assert_eq!(
            check_homecore_url(" http://homecore.local:8080/ ").unwrap(),
            "http://homecore.local:8080"
        );
        assert!(check_homecore_url("homecore.local:8080").is_err());
        assert!(check_homecore_url("ftp://homecore.local").is_err());
    }

    #[test]
    fn the_key_names_a_broker_the_runtime_can_dial() {
        let url = "http://homecore.local:8080";
        assert_eq!(broker_host_for_key("0.0.0.0", url), "homecore.local");
        assert_eq!(broker_host_for_key("127.0.0.1", url), "homecore.local");
        // An external broker, or a broker bound to one address, is a real place.
        assert_eq!(broker_host_for_key("10.0.0.9", url), "10.0.0.9");
        assert_eq!(broker_host_for_key("mqtt.lan", url), "mqtt.lan");
        assert_eq!(
            broker_host_for_key("0.0.0.0", "http://[fd00::5]:8080"),
            "fd00::5"
        );
    }

    #[test]
    fn opening_the_broker_adds_a_login_for_core_when_there_is_none() {
        let before =
            "# my house\n[server]\nport = 8080\n\n[broker]\nhost = \"127.0.0.1\"\nport = 1883\n";
        let after = open_broker_in_config(before).unwrap();
        assert!(after.starts_with("# my house"), "{after}");
        let doc: toml::Value = toml::from_str(&after).unwrap();
        assert_eq!(doc["broker"]["host"].as_str(), Some("0.0.0.0"));
        assert_eq!(doc["broker"]["port"].as_integer(), Some(1883));
        let clients = doc["broker"]["clients"].as_array().unwrap();
        assert_eq!(clients[0]["id"].as_str(), Some("internal.core"));
        assert_eq!(clients[0]["password"].as_str().unwrap().len(), 32);
    }

    #[test]
    fn opening_the_broker_keeps_the_clients_already_there() {
        let before = "[broker]\nhost = \"127.0.0.1\"\n\n[[broker.clients]]\nid = \"internal.core\"\npassword = \"mine\"\n";
        let doc: toml::Value = toml::from_str(&open_broker_in_config(before).unwrap()).unwrap();
        let clients = doc["broker"]["clients"].as_array().unwrap();
        assert_eq!(clients.len(), 1);
        assert_eq!(clients[0]["password"].as_str(), Some("mine"));
    }

    fn logins(dir: &Path) -> BrokerLogins {
        let db = Arc::new(redb::Database::create(dir.join("t.redb")).unwrap());
        BrokerLogins {
            listed_topics: Vec::new(),
            runtimes: Arc::new(hc_state::PluginRuntimeStore::new(db).unwrap()),
            config_plugins_dir: dir.join("plugins"),
            plugins_dir: None,
            listed: vec![("plugin.listed".into(), dir.join("listed.toml"))],
            devices: None,
        }
    }

    /// The plugin logins an external broker is told are the ones the
    /// embedded broker takes: listed and installed, each with its password,
    /// and no file `accepts` wouldn't read.
    #[test]
    fn the_plugin_logins_are_the_ones_accepted() {
        let dir = tempfile::tempdir().unwrap();
        let l = logins(dir.path());
        std::fs::create_dir_all(dir.path().join("plugins")).unwrap();
        let cfg = |pw: &str| format!("[homecore]\nplugin_id = \"x\"\npassword = \"{pw}\"\n");
        std::fs::write(dir.path().join("listed.toml"), cfg("l-pw")).unwrap();
        std::fs::write(dir.path().join("plugins/plugin.hue.toml"), cfg("h-pw")).unwrap();
        std::fs::write(dir.path().join("plugins/plugin.none.toml"), "[homecore]\n").unwrap();
        std::fs::write(dir.path().join("plugins/.hidden.toml"), cfg("no")).unwrap();
        std::fs::write(dir.path().join("plugins/notes.txt"), cfg("no")).unwrap();
        let found = l.plugin_passwords();
        assert_eq!(
            found,
            [
                ("plugin.hue".to_string(), "h-pw".to_string()),
                ("plugin.listed".to_string(), "l-pw".to_string()),
            ]
        );
        for (id, pw) in &found {
            assert!(l.accepts(id, pw));
        }
    }

    /// A device's own login (Settings › Devices over MQTT) lets it in from the
    /// moment it is made, and not once it is removed.
    #[test]
    fn a_device_logs_in_with_its_own_login() {
        let dir = tempfile::tempdir().unwrap();
        let devices = Arc::new(crate::mqtt_logins::DeviceLogins::new(dir.path()));
        let mut l = logins(dir.path());
        l.devices = Some(Arc::clone(&devices));
        assert!(!l.accepts("tasmota-plug", "anything"));
        let pw = devices.add("tasmota", "tasmota-plug", "Plug").unwrap();
        assert!(l.accepts("tasmota-plug", &pw));
        assert!(!l.accepts("tasmota-plug", "wrong"));
        devices.remove("tasmota-plug").unwrap();
        assert!(!l.accepts("tasmota-plug", &pw));
    }

    fn runtime(id: &str, key_hash: &str) -> hc_state::RuntimeRecord {
        hc_state::RuntimeRecord {
            runtime_id: id.into(),
            name: "R".into(),
            kind: "python".into(),
            abi: String::new(),
            plugin_id: format!("plugin.python-{id}"),
            key_hash: key_hash.into(),
            homecore_url: "http://h:8080".into(),
            max_plugins: None,
            created_at: chrono::Utc::now(),
            arch: None,
            host_version: None,
            hostname: None,
            network_mode: None,
            source_ip: None,
            page_port: None,
            page_url: None,
            last_seen_at: None,
        }
    }

    /// A check-in wrote back the whole record it read when its request
    /// arrived: a runtime removed, or given a new key, while that request was
    /// in hand came back as it had been. It now changes only what the runtime
    /// reported, on the record as it is, and writes nothing when the runtime
    /// is gone or its key is no longer the one that was checked.
    #[test]
    fn a_check_in_never_brings_back_a_removed_runtime_or_an_old_key() {
        let dir = tempfile::tempdir().unwrap();
        let store = logins(dir.path()).runtimes;
        put_record(&store, &runtime("rt-1", "hash-1")).unwrap();
        let seen = store.get("rt-1").unwrap().unwrap();

        // Renamed since the request read it: the check-in keeps the new name.
        let mut renamed = seen.clone();
        renamed.name = "Garage".into();
        put_record(&store, &renamed).unwrap();
        let saved = check_in(&store, &seen, |r| r.hostname = Some("box".into()))
            .unwrap()
            .expect("still there, same key");
        assert_eq!(saved.name, "Garage");
        let stored = store.get("rt-1").unwrap().unwrap();
        assert_eq!(stored.name, "Garage");
        assert_eq!(stored.hostname.as_deref(), Some("box"));

        // Key reset since: the old key's check-in changes nothing.
        let mut reset = stored.clone();
        reset.key_hash = "hash-2".into();
        put_record(&store, &reset).unwrap();
        assert!(check_in(&store, &seen, |r| r.hostname = Some("old".into()))
            .unwrap()
            .is_none());
        let stored = store.get("rt-1").unwrap().unwrap();
        assert_eq!(stored.key_hash, "hash-2");
        assert_eq!(stored.hostname.as_deref(), Some("box"));

        // Removed since: it stays removed.
        assert!(delete_record(&store, "rt-1").unwrap());
        assert!(check_in(&store, &reset, |r| r.hostname = Some("x".into()))
            .unwrap()
            .is_none());
        assert!(store.get("rt-1").unwrap().is_none());
    }

    #[test]
    fn a_runtime_logs_in_with_its_secret() {
        let dir = tempfile::tempdir().unwrap();
        let l = logins(dir.path());
        let key = hc_auth::api_key::generate().unwrap();
        l.runtimes
            .upsert(&hc_state::RuntimeRecord {
                runtime_id: "rt-1".into(),
                name: "R".into(),
                kind: "python".into(),
                abi: "cp312-manylinux_2_28".into(),
                plugin_id: "plugin.python-rt1".into(),
                key_hash: key.hash.clone(),
                homecore_url: "http://h:8080".into(),
                max_plugins: None,
                created_at: chrono::Utc::now(),
                arch: None,
                host_version: None,
                hostname: None,
                network_mode: None,
                source_ip: None,
                page_port: None,
                page_url: None,
                last_seen_at: None,
            })
            .unwrap();
        assert!(l.accepts("plugin.python-rt1", &key.full_token));
        assert!(!l.accepts("plugin.python-rt1", "wrong"));
    }

    #[test]
    fn a_plugin_logs_in_with_the_password_in_its_config() {
        let dir = tempfile::tempdir().unwrap();
        let l = logins(dir.path());
        std::fs::create_dir_all(dir.path().join("plugins")).unwrap();
        std::fs::write(
            dir.path().join("plugins/plugin.demo.toml"),
            "[homecore]\nplugin_id = \"plugin.demo\"\npassword = \"p1\"\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("listed.toml"),
            "[homecore]\npassword = \"p2\"\n",
        )
        .unwrap();
        assert!(l.accepts("plugin.demo", "p1"));
        assert!(!l.accepts("plugin.demo", "p2"));
        assert!(l.accepts("plugin.listed", "p2"));
        // Removed means its file is gone, and so is the login.
        std::fs::remove_file(dir.path().join("plugins/plugin.demo.toml")).unwrap();
        assert!(!l.accepts("plugin.demo", "p1"));
    }

    /// A plugin connects as itself. Logged in under its own name with
    /// another plugin's (or core's) client id, the broker would push that
    /// one off for it, each time it connected: one copy keeping another off
    /// the broker for good.
    #[test]
    fn a_plugin_cannot_take_another_logins_client_id() {
        let dir = tempfile::tempdir().unwrap();
        let l = logins(dir.path());
        std::fs::create_dir_all(dir.path().join("plugins")).unwrap();
        for id in ["plugin.zwave", "plugin.zwave-2"] {
            std::fs::write(
                dir.path().join(format!("plugins/{id}.toml")),
                format!("[homecore]\npassword = \"{id}-pw\"\n"),
            )
            .unwrap();
        }
        assert!(l.accepts_as("plugin.zwave-2", "plugin.zwave-2", "plugin.zwave-2-pw"));
        assert!(!l.accepts_as("plugin.zwave", "plugin.zwave-2", "plugin.zwave-2-pw"));
        assert!(!l.accepts_as("plugin.listed", "plugin.zwave-2", "plugin.zwave-2-pw"));
        assert!(!l.accepts_as("internal.core", "plugin.zwave-2", "plugin.zwave-2-pw"));
        // A client id of its own making is fine (the runtime's key check).
        assert!(l.accepts_as(
            "plugin.zwave-2.keycheck",
            "plugin.zwave-2",
            "plugin.zwave-2-pw"
        ));
    }

    #[test]
    fn a_username_cannot_reach_outside_config_plugins() {
        let dir = tempfile::tempdir().unwrap();
        let l = logins(dir.path());
        std::fs::write(
            dir.path().join("listed.toml"),
            "[homecore]\npassword = \"p\"\n",
        )
        .unwrap();
        assert!(!l.accepts("../listed", "p"));
        assert!(!l.accepts("..", "p"));
        assert!(!l.accepts("plugin.none", ""));
    }
}
