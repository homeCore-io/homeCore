//! Plugin **sources**: other places the Catalog finds plugins, beside
//! homeCore's own registry.
//!
//! A source is a signed index at an https address, in the registry's format
//! with a `source` block and a few fields beside each plugin (who published
//! it, open or closed source, what it asks for, whether it was withdrawn).
//! It holds no packages: those stay where the index says, and each is checked
//! against the sha256 the signed index lists.
//!
//! What this module keeps true:
//!
//! - **The key is pinned.** An admin adds a source by address, is shown the
//!   fingerprint of its key and confirms it. From then on only an index
//!   signed by that key is accepted. A source that starts signing with
//!   another key is refused, and says so, until an admin confirms the new
//!   key ([`Sources::accept_key`]).
//! - **An index is hostile input.** It is capped in size, every id, version
//!   and address in it is checked, and an entry that fails is left out by
//!   itself ([`parse_index`]).
//! - **No going back.** An index older than the last one accepted is refused
//!   ([`rollback`]).
//! - **A failing source fails alone.** Its problem is kept, logged and shown;
//!   the Catalog still lists everything else.
//! - **homeCore's own ids are homeCore's.** A source's plugin with an id the
//!   registry lists is hidden, with the reason; so is one an earlier source
//!   already lists ([`Sources::catalog`]).
//!
//! The list and the pins are kept in `config/plugins/sources.json`, beside
//! the list of installed plugins, and travel with a backup.

use crate::plugin_install::{InstallOrigin, ListedAsks};
use crate::registry::{
    compare_versions, ArtifactRef, IconRef, PluginVersion, RegistryClient, RegistryIndex,
    RegistryPlugin,
};
use axum::http::StatusCode;
use hc_types::PluginNotice;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// The file the sources and their pins are kept in, in the central plugin
/// config folder.
pub const SOURCES_FILE: &str = "sources.json";
/// The id homeCore's own registry is listed under. No source can take it.
pub const OFFICIAL_ID: &str = "homecore";
/// What homeCore's own registry is called where a source is named.
pub const OFFICIAL_REGISTRY: &str = "homeCore's registry";
/// Where homeCore's community plugins source is. It is offered, never added by itself.
pub const COMMUNITY_URL: &str = "https://plugins.homecore.io/index.json";
/// The key homeCore's community plugins source signs its list with. A list at that
/// address signed with any other is not the community plugins source, whatever key is
/// published beside it. A new key for the source arrives with a homeCore update.
pub const COMMUNITY_KEY: &str = "cpf7jPoYaNLmtnlfvAiJqYrfwiNX4wQfXHQFuFMIyMY=";

/// Notice on an installed plugin its source has withdrawn.
pub const WITHDRAWN: &str = "withdrawn";
/// Notice on an installed plugin whose source was removed or turned off.
pub const SOURCE_GONE: &str = "source_gone";

const INDEX_MAX: u64 = 4 * 1024 * 1024;
const SIG_MAX: u64 = 1024;
const KEY_MAX: u64 = 1024;
const PLUGINS_MAX: usize = 2000;
const VERSIONS_MAX: usize = 200;
const ARTIFACTS_MAX: usize = 32;
const ARTIFACT_MAX_BYTES: u64 = 256 * 1024 * 1024;
const HOSTS_MAX: usize = 16;
const URL_MAX: usize = 600;

/// How long a source's index is used before it is read again for the Catalog.
const FRESH_FOR: Duration = Duration::from_secs(10 * 60);
/// How often every source is read with nobody asking, so a withdrawal is
/// noticed on a house nobody is looking at.
const REFRESH_EVERY: Duration = Duration::from_secs(6 * 60 * 60);
/// A source that has given no index homeCore accepts for this long is stale.
const STALE_AFTER_HOURS: i64 = 72;
/// A source whose index says when it was made, and that was this long ago.
const QUIET_AFTER_DAYS: i64 = 60;

/// Ids a source cannot be listed under.
const RESERVED_IDS: [&str; 8] = [
    OFFICIAL_ID,
    "registry",
    "official",
    "local",
    "core",
    "declared",
    "runtime",
    "runtime-host",
];

/// What is wrong, why, and what to do about it. Logged, kept on the source
/// and given to the app as it is.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Problem {
    pub code: String,
    pub message: String,
    pub remedy: String,
    /// The HTTP status an API call that ran into it answers with.
    #[serde(skip)]
    pub status: u16,
    /// What an API answer carries beside the words: the risk to show.
    #[serde(skip)]
    pub risk: Option<Value>,
}

impl Problem {
    fn new(status: u16, code: &str, message: impl Into<String>, remedy: impl Into<String>) -> Self {
        Self {
            code: code.to_string(),
            message: message.into(),
            remedy: remedy.into(),
            status,
            risk: None,
        }
    }

    pub fn status(&self) -> StatusCode {
        StatusCode::from_u16(self.status).unwrap_or(StatusCode::BAD_REQUEST)
    }

    pub fn body(&self) -> Value {
        let mut body = json!({ "error": self.message, "code": self.code, "remedy": self.remedy });
        if let Some(risk) = &self.risk {
            body["risk"] = risk.clone();
        }
        body
    }
}

impl std::fmt::Display for Problem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} {}", self.message, self.remedy)
    }
}

/// What may be fetched. Always https, but for a trial on this machine.
#[derive(Debug, Clone, Copy, Default)]
pub struct Policy {
    /// Tests and trials serve a source from this machine over plain http.
    pub(crate) loopback_http: bool,
}

/// The variable that lets a source be `http://127.0.0.1` ([`Policy::from_env`]).
pub const TRIAL_HTTP_ENV: &str = "HOMECORE_TRIAL_SOURCE_HTTP_ON_LOOPBACK";

impl Policy {
    /// https only, unless homeCore was started with [`TRIAL_HTTP_ENV`] set
    /// to `1`: then a source, its packages and its icons may also be plain
    /// http on `127.0.0.1`, and nowhere else. For trying a source being built
    /// on the machine homeCore runs on; off unless asked for, and said in
    /// the log when on.
    pub fn from_env() -> Self {
        Self::trial(std::env::var(TRIAL_HTTP_ENV).ok().as_deref())
    }

    fn trial(value: Option<&str>) -> Self {
        Self {
            loopback_http: value == Some("1"),
        }
    }

    /// Whether plain http to this machine is allowed.
    pub fn loopback_http(&self) -> bool {
        self.loopback_http
    }
}

/// The `source` block of an index: the source about itself.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SourceBlock {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub description: String,
    /// A link to the source's rules.
    #[serde(default)]
    pub rules: String,
    #[serde(default)]
    pub contact: String,
    #[serde(default)]
    pub key_id: String,
    /// The hosts packages may be on. Absent: `github.com` and the source's own.
    #[serde(default)]
    pub artifact_hosts: Option<Vec<String>>,
    /// A number that only goes up, when the source keeps one.
    #[serde(default)]
    pub serial: Option<u64>,
    /// When the index was made, when the source says.
    #[serde(default)]
    pub generated: Option<String>,
}

/// A plugin or a version its source took back.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Withdrawn {
    #[serde(default)]
    pub reason: String,
    #[serde(default)]
    pub date: String,
}

#[derive(Deserialize, Default)]
struct PluginExtras {
    #[serde(default)]
    repo: String,
    #[serde(default)]
    publisher: String,
    #[serde(default)]
    source: String,
    #[serde(default)]
    license: String,
    #[serde(default)]
    contact: String,
    #[serde(default)]
    listed: String,
    #[serde(default)]
    withdrawn: Option<Withdrawn>,
    #[serde(default)]
    versions: Vec<VersionExtras>,
}

#[derive(Deserialize, Default)]
struct VersionExtras {
    #[serde(default)]
    version: String,
    #[serde(default)]
    withdrawn: Option<Withdrawn>,
}

/// One plugin as a source lists it, checked.
#[derive(Debug, Clone)]
pub struct SourcePlugin {
    pub plugin: RegistryPlugin,
    pub repo: String,
    pub publisher: String,
    /// `open` or `closed`: whether its code can be read.
    pub code: String,
    pub license: String,
    pub contact: String,
    pub listed: String,
    pub withdrawn: Option<Withdrawn>,
    pub withdrawn_versions: BTreeMap<String, Withdrawn>,
}

/// A source's index, verified and checked.
#[derive(Debug, Clone, Default)]
pub struct SourceIndex {
    pub source: SourceBlock,
    pub plugins: Vec<SourcePlugin>,
    /// Entries left out, and why: `(id, reason)`.
    pub skipped: Vec<(String, String)>,
    /// The newest version listed of every plugin, entries left out included:
    /// what a later index may not go below.
    pub high: BTreeMap<String, String>,
}

impl SourceIndex {
    pub fn plugin(&self, id: &str) -> Option<&SourcePlugin> {
        self.plugins.iter().find(|p| p.plugin.id == id)
    }
}

/// One line that can go in a log or on a screen: nothing unprintable, and
/// not longer than `max`.
fn clean(text: &str, max: usize) -> String {
    text.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(max)
        .collect::<String>()
        .trim()
        .to_string()
}

fn plain_line(text: &str, min: usize, max: usize) -> bool {
    let n = text.chars().count();
    n >= min && n <= max && text == text.trim() && !text.chars().any(char::is_control)
}

fn slug_ok(id: &str) -> bool {
    let b = id.as_bytes();
    !b.is_empty()
        && b.len() <= 32
        && (b[0].is_ascii_lowercase() || b[0].is_ascii_digit())
        && b.iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-')
}

/// A plugin id a source may list: `plugin.` and a short name. Never one that
/// reads as a copy of another plugin (`plugin.zwave-2`), which is how
/// homeCore names second copies.
pub fn plugin_id_ok(id: &str) -> Result<(), String> {
    let Some(name) = id.strip_prefix("plugin.") else {
        return Err("its id does not start with `plugin.`".into());
    };
    let b = name.as_bytes();
    let shaped = !b.is_empty()
        && b.len() <= 48
        && (b[0].is_ascii_lowercase() || b[0].is_ascii_digit())
        && b.iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(*c, b'-' | b'_'));
    if !shaped {
        return Err("its id is not `plugin.` and a name of a-z, 0-9, - and _ (48 at most)".into());
    }
    if let Some((_, n)) = name.rsplit_once('-') {
        if !n.is_empty() && n.bytes().all(|c| c.is_ascii_digit()) {
            return Err(
                "its id ends in a number, which is how homeCore names a second copy of a plugin"
                    .into(),
            );
        }
    }
    if crate::plugin_install::instance_clash(id, &|_| false).is_some() {
        return Err("its id is a name of homeCore's own".into());
    }
    Ok(())
}

/// `MAJOR.MINOR.PATCH`, with an optional pre-release part.
fn version_ok(v: &str) -> bool {
    let (core, pre) = match v.split_once('-') {
        Some((c, p)) => (c, Some(p)),
        None => (v, None),
    };
    let nums: Vec<&str> = core.split('.').collect();
    let num = |s: &&str| {
        !s.is_empty()
            && s.len() <= 9
            && s.bytes().all(|b| b.is_ascii_digit())
            && (s.len() == 1 || !s.starts_with('0'))
    };
    nums.len() == 3
        && nums.iter().all(num)
        && pre.is_none_or(|p| {
            !p.is_empty()
                && p.len() <= 32
                && p.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'.')
        })
}

fn token_ok(s: &str, max: usize) -> bool {
    s.len() <= max
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
}

fn host_ok(h: &str) -> bool {
    !h.is_empty()
        && h.len() <= 253
        && h.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'.'))
}

/// Whether `url` is one homeCore will fetch from: https, no login in it, and
/// on one of `hosts` when given. Returns its host.
pub fn check_url(url: &str, policy: Policy, hosts: Option<&[String]>) -> Result<String, String> {
    if url.len() > URL_MAX {
        return Err(format!("the address is longer than {URL_MAX} characters"));
    }
    if url.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err("the address has a space or a control character in it".into());
    }
    let parsed = reqwest::Url::parse(url).map_err(|e| format!("it is not an address ({e})"))?;
    let host = parsed
        .host_str()
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    let loopback = policy.loopback_http && parsed.scheme() == "http" && host == "127.0.0.1";
    if parsed.scheme() != "https" && !loopback {
        return Err(format!(
            "the address is {}, not https",
            clean(parsed.scheme(), 16)
        ));
    }
    if host.is_empty() {
        return Err("the address names no host".into());
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("the address carries a login".into());
    }
    if let Some(hosts) = hosts {
        if !hosts.contains(&host) {
            return Err(format!(
                "it is on {host}, and this source's packages may only be on {}",
                hosts.join(", ")
            ));
        }
    }
    Ok(host)
}

/// The index address for what an admin typed: `source.example.net` and
/// `https://source.example.net/` both mean `https://source.example.net/index.json`.
pub fn index_url(typed: &str, policy: Policy) -> Result<String, Problem> {
    let typed = typed.trim();
    let bad = |why: String| {
        Problem::new(
            422,
            "bad_url",
            format!("That is not a source address homeCore can use: {why}."),
            "Type the address the source gives, starting with https://",
        )
    };
    if typed.is_empty() {
        return Err(bad("it is empty".into()));
    }
    let with_scheme = if typed.contains("://") {
        typed.to_string()
    } else {
        format!("https://{typed}")
    };
    check_url(&with_scheme, policy, None).map_err(bad)?;
    let parsed = reqwest::Url::parse(&with_scheme).map_err(|e| bad(e.to_string()))?;
    if parsed.query().is_some() || parsed.fragment().is_some() {
        return Err(bad("it has a ? or a # part".into()));
    }
    let mut url = parsed.to_string();
    if !url.ends_with(".json") {
        if !url.ends_with('/') {
            url.push('/');
        }
        url.push_str("index.json");
    }
    Ok(url)
}

/// The address of a file beside the index.
fn beside(index_url: &str, name: &str) -> String {
    match index_url.rfind('/') {
        Some(i) => format!("{}{name}", &index_url[..=i]),
        None => name.to_string(),
    }
}

/// The fingerprint of a source's key: the sha256 of its 32 bytes, in hex.
pub fn fingerprint(key_b64: &str) -> Result<String, String> {
    use base64::Engine;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(key_b64.trim())
        .map_err(|_| "it is not base64".to_string())?;
    if bytes.len() != 32 {
        return Err(format!("it is {} bytes, and a key is 32", bytes.len()));
    }
    Ok(crate::registry::sha256_hex(&bytes))
}

/// The start of a fingerprint as people compare it: `7f3a 91c2 04be d5e8`.
pub fn fingerprint_short(fp: &str) -> String {
    fp.as_bytes()
        .chunks(4)
        .take(4)
        .map(|c| String::from_utf8_lossy(c).into_owned())
        .collect::<Vec<_>>()
        .join(" ")
}

/// Whether a name borrows homeCore's: "Home-Core 0fficial" does.
fn passes_off(name: &str) -> bool {
    let flat: String = name
        .to_lowercase()
        .replace('0', "o")
        .replace('1', "l")
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .collect();
    flat.contains("homecore") || flat.contains("official")
}

/// Refuse a key published at the community plugins source's address that is not the
/// one homeCore knows: whoever answers there is then not the community plugins source.
fn known_key(url: &str, key: &str) -> Result<(), Problem> {
    if url != COMMUNITY_URL || key == COMMUNITY_KEY {
        return Ok(());
    }
    Err(Problem::new(
        502,
        "bad_key",
        format!(
            "The key published at {url} is not the key of homeCore community plugins, so its \
             list is not used."
        ),
        "Update homeCore, which brings a new key if the source changed its own. If homeCore is \
         up to date, something between this computer and the source is answering for it: \
         check the network and try again later",
    ))
}

/// `community` for homeCore's community plugins source, `other` for any other.
fn kind_of(url: &str) -> &'static str {
    if url.starts_with("https://plugins.homecore.io/") {
        "community"
    } else {
        "other"
    }
}

/// What an admin is told before adding a source. homeCore's own community
/// list is hosted by homeCore, so "does not run it" would be untrue there:
/// what holds is that nobody reviewed what authors list on it.
fn preview_statement(kind: &str, name: &str) -> String {
    if kind == "community" {
        format!(
            "homeCore hosts {name} but does not review, test or vouch for what authors list \
             on it. Add it only if you will check each plugin before you install it."
        )
    } else {
        format!(
            "homeCore does not run {name} and has not looked at what is in it. Add it only if \
             you trust who runs it."
        )
    }
}

/// The name a source is shown by: its own, unless that borrows homeCore's
/// and it is not homeCore's source; then its host.
fn shown_name(name: &str, url: &str) -> String {
    let host = reqwest::Url::parse(url)
        .ok()
        .and_then(|u| u.host_str().map(str::to_string))
        .unwrap_or_else(|| "source".into());
    let name = clean(name, 60);
    if name.is_empty() || (passes_off(&name) && kind_of(url) != "community") {
        host
    } else {
        name
    }
}

/// What an installed plugin is pinned to: the source and the publisher the
/// source names, as one string. `community:dana/hc-shelly` from the source
/// `community`; `sam:sam@example.net` from the source `sam`.
pub fn pin(source_id: &str, publisher: &str) -> String {
    let own = format!("{source_id}:");
    if publisher.starts_with(&own) && publisher.len() > own.len() {
        publisher.to_string()
    } else if publisher.is_empty() {
        format!("{own}{source_id}")
    } else {
        format!("{own}{publisher}")
    }
}

/// `source` on an installed plugin's record that came from the source `id`.
pub fn record_source(source_id: &str) -> String {
    format!("source:{source_id}")
}

/// The source an installed plugin came from, from its record's `source`.
pub fn source_id_of(source: &str) -> Option<&str> {
    source.strip_prefix("source:").filter(|s| !s.is_empty())
}

/// Parse and check a source's index. Its signature is checked by the caller,
/// first. A plugin entry that is wrong is left out by itself and named in
/// `skipped`; the index is refused only when it is not one at all.
pub fn parse_index(bytes: &[u8], policy: Policy, from: &str) -> Result<SourceIndex, Problem> {
    let bad = |why: String| {
        Problem::new(
            502,
            "bad_index",
            format!("The source's list can't be used: {why}."),
            "Nothing from this source is offered until it publishes a list homeCore can read; \
             tell whoever runs the source",
        )
    };
    let root: Value =
        serde_json::from_slice(bytes).map_err(|e| bad(format!("it is not JSON ({e})")))?;
    if root.get("schema").and_then(Value::as_str) != Some("1") {
        return Err(bad("its schema is not \"1\"".into()));
    }
    let source: SourceBlock = match root.get("source") {
        Some(v) if v.is_object() => serde_json::from_value(v.clone())
            .map_err(|e| bad(format!("its source block is wrong ({e})")))?,
        _ => {
            return Err(bad(
                "it has no source block, so it does not say which source it is".into(),
            ))
        }
    };
    if !slug_ok(&source.id) {
        return Err(bad(
            "the source's id is not a short name of a-z, 0-9 and -".into()
        ));
    }
    if !plain_line(&source.name, 2, 60) {
        return Err(bad(
            "the source's name is not one line of 2 to 60 characters".into(),
        ));
    }
    let index_host = check_url(from, policy, None)
        .map_err(|e| bad(format!("the address it came from is not usable: {e}")))?;
    let hosts: Vec<String> = match &source.artifact_hosts {
        Some(list) => {
            if list.len() > HOSTS_MAX || !list.iter().all(|h| host_ok(h)) {
                return Err(bad(format!(
                    "its list of package hosts is not {HOSTS_MAX} host names at most"
                )));
            }
            list.clone()
        }
        None => vec!["github.com".to_string(), index_host],
    };
    let entries = match root.get("plugins") {
        Some(Value::Array(a)) => a,
        _ => return Err(bad("it has no list of plugins".into())),
    };
    if entries.len() > PLUGINS_MAX {
        return Err(bad(format!(
            "it lists {} plugins, and a source may list {PLUGINS_MAX}",
            entries.len()
        )));
    }

    let mut out = SourceIndex {
        source,
        ..Default::default()
    };
    let mut seen: HashSet<String> = HashSet::new();
    for entry in entries {
        let named = clean(entry.get("id").and_then(Value::as_str).unwrap_or("?"), 64);
        let plugin: RegistryPlugin = match serde_json::from_value(entry.clone()) {
            Ok(p) => p,
            Err(e) => {
                out.skipped
                    .push((named, format!("its entry is not a plugin ({e})")));
                continue;
            }
        };
        // What a later index may not go below, whatever else is wrong here.
        if plugin_id_ok(&plugin.id).is_ok() {
            let newest = plugin
                .versions
                .iter()
                .map(|v| v.version.as_str())
                .filter(|v| version_ok(v))
                .reduce(|a, b| {
                    if compare_versions(b, a) == std::cmp::Ordering::Greater {
                        b
                    } else {
                        a
                    }
                });
            if let Some(v) = newest {
                let keep = out
                    .high
                    .get(&plugin.id)
                    .is_none_or(|have| compare_versions(v, have) == std::cmp::Ordering::Greater);
                if keep {
                    out.high.insert(plugin.id.clone(), v.to_string());
                }
            }
        }
        if !seen.insert(plugin.id.clone()) {
            out.skipped
                .push((named, "the source lists this id twice".into()));
            continue;
        }
        let extras: PluginExtras = match serde_json::from_value(entry.clone()) {
            Ok(x) => x,
            Err(e) => {
                out.skipped
                    .push((named, format!("its source fields are wrong ({e})")));
                continue;
            }
        };
        match check_plugin(plugin, extras, policy, &hosts) {
            Ok(p) => out.plugins.push(p),
            Err(why) => out.skipped.push((named, why)),
        }
    }
    Ok(out)
}

/// Whether one listed package says plainly where it runs. A native one
/// names a computer and nothing else. One for a plugin runtime names the
/// runtime kind, Linux, and an ABI of an interpreter series and a platform
/// (`node24-glibc_2_28`, `cp313-manylinux_2_28`): the series is how homeCore
/// chooses one of its own interpreters, so a build that names none can never
/// run and is refused here and not at install.
fn check_build(a: &ArtifactRef) -> Result<(), String> {
    use hc_api_types::plugin_runtimes::{platform_of, series_of, valid_kind};
    if a.is_native() {
        if !a.abi.is_empty() {
            return Err(format!(
                "a package homeCore runs itself names an ABI ({}); only one for a plugin \
                 runtime does",
                a.abi
            ));
        }
        if !a.engines.is_empty() {
            return Err(
                "a package homeCore runs itself lists engines; only one for a plugin \
                 runtime does"
                    .into(),
            );
        }
        return Ok(());
    }
    if !valid_kind(&a.runtime) {
        return Err(format!(
            "a package's runtime {:?} is not a runtime kind (lowercase letters and digits)",
            clean(&a.runtime, 16)
        ));
    }
    if a.os != "linux" {
        return Err(format!(
            "a package for the {} runtime is for {}; plugin runtimes are Linux",
            a.runtime, a.os
        ));
    }
    let named = series_of(&a.abi).filter(|s| s.len() <= 24);
    let platform = platform_of(&a.abi);
    if named.is_none() || platform.is_empty() || platform.contains('-') {
        return Err(format!(
            "a package for the {} runtime has the ABI {:?}, which is not an interpreter series \
             and a platform (node24-glibc_2_28, cp313-manylinux_2_28)",
            a.runtime,
            clean(&a.abi, 64)
        ));
    }
    if a.engines.len() > 4 {
        return Err("a package lists more than 4 engines".into());
    }
    for e in &a.engines {
        if !valid_kind(&e.kind)
            || e.kind.len() > 32
            || !token_ok(&e.series, 16)
            || e.series.is_empty()
        {
            return Err("a package's engines are not each a kind and a series".into());
        }
    }
    Ok(())
}

fn check_plugin(
    mut plugin: RegistryPlugin,
    x: PluginExtras,
    policy: Policy,
    hosts: &[String],
) -> Result<SourcePlugin, String> {
    plugin_id_ok(&plugin.id)?;
    if plugin.name.is_empty() {
        plugin.name = plugin.id.clone();
    }
    if !plain_line(&plugin.name, 1, 60) {
        return Err("its name is not one line of 60 characters at most".into());
    }
    if plugin.description.chars().count() > 300 || plugin.description.chars().any(char::is_control)
    {
        return Err("its description is not one line of 300 characters at most".into());
    }
    if !plain_line(&plugin.category, 0, 40) {
        return Err("its category is not one line of 40 characters at most".into());
    }
    if plugin.versions.len() > VERSIONS_MAX {
        return Err(format!(
            "it lists {} versions, and a plugin may list {VERSIONS_MAX}",
            plugin.versions.len()
        ));
    }
    if plugin.topics.len() > 8
        || !plugin
            .topics
            .iter()
            .all(|t| token_ok(t, 64) && !t.is_empty())
    {
        return Err("its MQTT topic branches are not 8 plain names at most".into());
    }
    let mut versions: HashSet<&str> = HashSet::new();
    for v in &plugin.versions {
        if !version_ok(&v.version) {
            return Err(format!(
                "its version {:?} is not MAJOR.MINOR.PATCH",
                clean(&v.version, 40)
            ));
        }
        if !versions.insert(&v.version) {
            return Err(format!("it lists version {} twice", v.version));
        }
        let at = |why: String| format!("version {}: {why}", v.version);
        if !v.min_core.is_empty() && !version_ok(&v.min_core) {
            return Err(at("the homeCore version it needs is not a version".into()));
        }
        if v.artifacts.len() > ARTIFACTS_MAX {
            return Err(at(format!("more than {ARTIFACTS_MAX} packages")));
        }
        if let Some(asks) = &v.asks {
            if asks.listen.len() > 16 || asks.listen.contains(&0) {
                return Err(at(
                    "the ports it asks for are not 16 real ports at most".into()
                ));
            }
            let dev_ok = |d: &String| {
                d.len() <= 128
                    && d.starts_with("/dev/")
                    && !d.contains("..")
                    && d.bytes().all(|b| b.is_ascii_graphic())
            };
            if asks.devices.len() > 16 || !asks.devices.iter().all(dev_ok) {
                return Err(at(
                    "the devices it asks for are not 16 paths under /dev/ at most".into(),
                ));
            }
        }
        let mut builds: HashSet<(&str, &str, &str, &str)> = HashSet::new();
        for a in &v.artifacts {
            if !builds.insert((&a.runtime, &a.abi, &a.os, &a.arch)) {
                return Err(at(format!(
                    "it lists two packages for the same place ({} {} {} {})",
                    a.runtime, a.abi, a.os, a.arch
                )));
            }
            if !token_ok(&a.os, 16)
                || !token_ok(&a.arch, 16)
                || !token_ok(&a.runtime, 16)
                || !token_ok(&a.abi, 64)
                || !token_ok(&a.key_id, 64)
            {
                return Err(at("a package's platform is not plain names".into()));
            }
            if let Err(why) = check_build(a) {
                return Err(at(why));
            }
            check_url(&a.url, policy, Some(hosts))
                .map_err(|e| at(format!("a package's address is refused: {e}")))?;
            if a.sha256.len() != 64 || !a.sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(at("a package's sha256 is not one".into()));
            }
            if a.size > ARTIFACT_MAX_BYTES {
                return Err(at(format!(
                    "a package is listed as {} bytes, and one may be {ARTIFACT_MAX_BYTES}",
                    a.size
                )));
            }
        }
    }
    let code = match x.source.as_str() {
        "open" => "open",
        "closed" | "" => "closed",
        other => {
            return Err(format!(
                "its source is {:?}, not open or closed",
                clean(other, 20)
            ))
        }
    };
    if !plain_line(&x.publisher, 0, 200) || !plain_line(&x.license, 0, 64) {
        return Err("its publisher or license is not one short line".into());
    }
    let repo = match x.repo.split_once('/') {
        Some((owner, name))
            if !owner.is_empty()
                && !name.is_empty()
                && owner.len() <= 39
                && name.len() <= 100
                && token_ok(owner, 39)
                && token_ok(name, 100)
                && name != "."
                && name != ".." =>
        {
            x.repo.clone()
        }
        _ if x.repo.is_empty() => String::new(),
        _ => return Err("its repo is not owner/name".into()),
    };
    // A contact is a link or a mail address, and is shown as one: anything
    // else is not shown.
    let contact = if check_url(&x.contact, policy, None).is_ok()
        || (x.contact.len() <= 200
            && x.contact.split_once('@').is_some_and(|(a, b)| {
                !a.is_empty() && b.contains('.') && token_ok(b, 190) && token_ok(a, 64)
            })) {
        x.contact.clone()
    } else {
        String::new()
    };
    let tidy = |w: Withdrawn| Withdrawn {
        reason: clean(&w.reason, 300),
        date: clean(&w.date, 32),
    };
    let withdrawn_versions = x
        .versions
        .into_iter()
        .filter_map(|v| v.withdrawn.map(|w| (v.version, tidy(w))))
        .collect();
    Ok(SourcePlugin {
        plugin,
        repo,
        publisher: x.publisher,
        code: code.to_string(),
        license: x.license,
        contact,
        listed: clean(&x.listed, 32),
        withdrawn: x.withdrawn.map(tidy),
        withdrawn_versions,
    })
}

/// A source as homeCore keeps it: where it is, the key an admin confirmed,
/// and how far its index has got.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SourceRecord {
    pub id: String,
    pub url: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub rules: String,
    #[serde(default)]
    pub contact: String,
    /// The id the source's own index gives it. A later index must say the same.
    #[serde(default)]
    pub index_id: String,
    /// The pinned key: base64 of the 32 bytes.
    pub key: String,
    #[serde(default)]
    pub key_id: String,
    #[serde(default = "yes")]
    pub enabled: bool,
    #[serde(default)]
    pub added_at: String,
    #[serde(default)]
    pub added_by: String,
    /// Written in `homecore.toml`, not added in the app.
    #[serde(default)]
    pub declared: bool,
    /// The index's `serial` when last accepted.
    #[serde(default)]
    pub serial: Option<u64>,
    /// The newest version seen of each plugin.
    #[serde(default)]
    pub seen: BTreeMap<String, String>,
    /// When an index was last accepted.
    #[serde(default)]
    pub accepted_at: String,
}

fn yes() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Removed {
    id: String,
    fingerprint: String,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Saved {
    #[serde(default)]
    sources: Vec<SourceRecord>,
    /// Ids sources had here, and the key each had: an id goes back only to
    /// the same key, so a plugin pinned to a removed source is never updated
    /// by another source that took its name.
    #[serde(default)]
    removed: Vec<Removed>,
}

/// A source written in `homecore.toml`.
#[derive(Debug, Clone)]
pub struct DeclaredSource {
    pub url: String,
    pub name: Option<String>,
    pub public_key: String,
    pub enabled: bool,
}

/// Refuse an index older than the last one accepted from this source: a lower
/// `serial`, a plugin that is gone, or a plugin whose newest version went
/// down. A source only ever adds; a withdrawn version stays listed.
pub fn rollback(rec: &SourceRecord, idx: &SourceIndex) -> Result<(), Problem> {
    let older = |why: String| {
        Problem::new(
            502,
            "rolled_back",
            format!(
                "{} gave a list older than the one homeCore last accepted: {why}.",
                rec.name
            ),
            "The newer list is kept. If the source really took this back, an admin can accept \
             its list as it is now in Settings, Plugins, Sources",
        )
    };
    match (rec.serial, idx.source.serial) {
        (Some(had), Some(now)) if now < had => {
            return Err(older(format!("its serial is {now}, and it was {had}")))
        }
        (Some(had), None) => {
            return Err(older(format!(
                "it carries no serial, and the last one was {had}"
            )))
        }
        _ => {}
    }
    for (id, had) in &rec.seen {
        match idx.high.get(id) {
            None => return Err(older(format!("{id} is no longer in it"))),
            Some(now) if compare_versions(now, had) == std::cmp::Ordering::Less => {
                return Err(older(format!(
                    "the newest {id} in it is {now}, and {had} was listed before"
                )))
            }
            _ => {}
        }
    }
    Ok(())
}

/// Check a source's index against its pinned key and what was accepted
/// before, and parse it.
pub fn verify_index(
    rec: &SourceRecord,
    bytes: &[u8],
    sig_text: &[u8],
    policy: Policy,
    accept_changed: bool,
) -> Result<SourceIndex, Problem> {
    use base64::Engine;
    let unsigned = |why: String| {
        Problem::new(
            502,
            "bad_signature",
            format!(
                "{}'s list is not signed by the key an admin confirmed for it ({why}).",
                rec.name
            ),
            "Nothing new from this source is used. If it goes on, the source was changed or \
             something sits between it and homeCore; ask whoever runs the source",
        )
    };
    let sig = base64::engine::general_purpose::STANDARD
        .decode(String::from_utf8_lossy(sig_text).trim())
        .map_err(|_| unsigned("its signature file is not base64".into()))?;
    crate::registry::verify_detached(bytes, &sig, &rec.key)
        .map_err(|e| unsigned(format!("{e:#}")))?;
    let idx = parse_index(bytes, policy, &rec.url)?;
    if !rec.index_id.is_empty() && idx.source.id != rec.index_id {
        return Err(Problem::new(
            502,
            "wrong_source",
            format!(
                "The list at {} now says it is the source `{}`, and it was `{}` when it was added.",
                rec.url, idx.source.id, rec.index_id
            ),
            "Nothing new from it is used. Remove the source and add it again if it was renamed \
             on purpose",
        ));
    }
    if !accept_changed {
        rollback(rec, &idx)?;
    }
    Ok(idx)
}

struct Live {
    client: Arc<RegistryClient>,
    index: Option<Arc<SourceIndex>>,
    checked: Option<Instant>,
    checked_at: String,
    problem: Option<Problem>,
    /// A key the source now signs with, which is not the pinned one.
    new_key: Option<String>,
}

impl Live {
    fn new(rec: &SourceRecord) -> Self {
        Self {
            client: Arc::new(RegistryClient::new(rec.url.clone(), rec.key.clone())),
            index: None,
            checked: None,
            checked_at: String::new(),
            problem: None,
            new_key: None,
        }
    }
}

#[derive(Default)]
struct Inner {
    saved: Saved,
    live: HashMap<String, Live>,
    /// The ids homeCore's own registry listed when last read.
    official_ids: Option<HashSet<String>>,
    /// The interpreters and engines homeCore's own registry listed when last
    /// read: the only ones a plugin runtime is ever given, for a source's
    /// plugin as for homeCore's own.
    managed: Option<Arc<Managed>>,
    /// Packages downloaded and checked while an admin installed them onto a
    /// runtime, by sha256, so the runtime is handed those same bytes.
    checked: HashMap<String, (Arc<tempfile::NamedTempFile>, std::time::Instant)>,
    /// The notices last put on installed plugins, to log each once.
    noted: HashMap<String, Vec<String>>,
}

/// An installed plugin, as a source's notices need it: wherever it runs.
#[derive(Debug, Clone)]
pub struct Held {
    pub id: String,
    /// `source:<id>` for one from a source.
    pub source: String,
    pub package: String,
    pub version: String,
}

/// What homeCore's own registry has for plugin runtimes.
#[derive(Debug)]
pub struct Managed {
    /// homeCore's own index with its plugins left out: the interpreters and
    /// the engines, and the code that chooses among them.
    pub index: RegistryIndex,
}

impl Managed {
    /// Whether homeCore has an interpreter a build could run on.
    fn has_interpreter(&self, a: &ArtifactRef) -> bool {
        hc_api_types::plugin_runtimes::series_of(&a.abi).is_some_and(|series| {
            self.index
                .newest_interpreter(&a.runtime, series, &a.arch)
                .is_some()
        })
    }
}

/// How long a package checked at install is kept for its runtime to fetch.
const CHECKED_FOR: std::time::Duration = std::time::Duration::from_secs(15 * 60);

/// Where one version of a source's plugin can run.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Runs {
    /// On homeCore's own computer.
    pub native: bool,
    /// On a plugin runtime of one of these kinds, each with a build homeCore
    /// has an interpreter for.
    pub runtimes: Vec<RunsOn>,
}

/// One build for a plugin runtime.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RunsOn {
    /// The runtime kind: `node`, `python`.
    pub kind: String,
    /// The interpreter series it was built for: `node24`, `cp313`.
    pub series: String,
    /// The platform a runtime must provide: `glibc_2_28`.
    pub platform: String,
    pub arch: String,
    /// The engines it runs beside itself, each as `kind series`.
    pub engines: Vec<String>,
}

/// Where `v` can run. With `managed` unknown (homeCore's own registry not
/// read yet) every well-formed runtime build counts.
pub fn runs(v: &PluginVersion, managed: Option<&Managed>) -> Runs {
    use hc_api_types::plugin_runtimes::{platform_of, series_of};
    Runs {
        native: v
            .artifact_for(std::env::consts::OS, std::env::consts::ARCH)
            .is_some(),
        runtimes: v
            .artifacts
            .iter()
            .filter(|a| !a.is_native())
            .filter(|a| managed.is_none_or(|m| m.has_interpreter(a)))
            .filter_map(|a| {
                Some(RunsOn {
                    kind: a.runtime.clone(),
                    series: series_of(&a.abi)?.to_string(),
                    platform: platform_of(&a.abi).to_string(),
                    arch: a.arch.clone(),
                    engines: a
                        .engines
                        .iter()
                        .map(|e| format!("{} {}", e.kind, e.series))
                        .collect(),
                })
            })
            .collect(),
    }
}

/// What a source's address gave, before anything is added.
#[derive(Debug, Clone, Serialize)]
pub struct Preview {
    pub url: String,
    pub id: String,
    pub name: String,
    pub kind: String,
    pub description: String,
    pub rules: String,
    pub contact: String,
    pub key_id: String,
    pub fingerprint: String,
    pub fingerprint_short: String,
    pub plugins: usize,
    /// Entries the source lists that homeCore would leave out.
    pub skipped: usize,
    pub statement: String,
    #[serde(skip)]
    key: String,
    #[serde(skip)]
    index: SourceIndex,
    /// The list and its signature as fetched, kept when the source is added.
    #[serde(skip)]
    raw: (Vec<u8>, Vec<u8>),
}

/// A plugin a source offers, checked and ready to download.
pub struct Resolved {
    pub source_id: String,
    pub source_name: String,
    /// `community` or `other`.
    pub source_kind: &'static str,
    /// The plugin's name, for messages.
    pub name: String,
    pub version: PluginVersion,
    /// The package homeCore itself runs on this computer, when the version
    /// has one.
    pub native: Option<ArtifactRef>,
    /// Where the version can run.
    pub runs: Runs,
    /// homeCore's own interpreters and engines, as last read. A source's
    /// plugin is given one of these and never one a source names.
    pub managed: Option<Arc<Managed>>,
    pub origin: InstallOrigin,
    pub single: bool,
    pub asks: ListedAsks,
    /// The MQTT topic branches outside `homecore/` its listing says it owns.
    pub topics: Vec<String>,
    /// `open` or `closed`: whether its code can be read.
    pub code: String,
    pub license: String,
    pub repo: String,
    pub client: Arc<RegistryClient>,
}

impl Resolved {
    /// The answer to an install that did not send `accept_risk`: what the
    /// person installing is to be shown and agree to. `on` is the plugin
    /// runtime it would run on, when not homeCore's own computer.
    pub fn risk_not_accepted(&self, plugin_id: &str, on: Option<&str>) -> Problem {
        let mut problem = Problem::new(
            409,
            "risk_not_accepted",
            "Installing a plugin that is not from homeCore's own source needs accept_risk: true.",
            "Show the person installing it the statement, and send accept_risk: true when \
             they agree",
        );
        problem.risk = Some(json!({
            "statement": risk_statement(&self.name, &self.source_name, &self.asks, on),
            "source": { "id": self.source_id, "name": self.source_name, "kind": self.source_kind },
            "plugin": plugin_id,
            "version": self.version.version,
            "publisher": self.origin.publisher,
            "source_code": self.code,
            "license": self.license,
            "repo": self.repo,
            "asks": self.asks,
            "contained": true,
            "network": true,
            "runs_on": on,
        }));
        problem
    }
}

/// The sources of this homeCore.
pub struct Sources {
    path: PathBuf,
    policy: Policy,
    http: reqwest::Client,
    inner: Mutex<Inner>,
}

impl Sources {
    /// Open the sources kept in `dir` (the central plugin config folder), with
    /// the ones `homecore.toml` declares.
    pub fn open(dir: &Path, declared: &[DeclaredSource]) -> Self {
        Self::open_with(dir, declared, Policy::default())
    }

    /// As [`Sources::open`], with what may be fetched given ([`Policy::from_env`]).
    pub fn open_with(dir: &Path, declared: &[DeclaredSource], policy: Policy) -> Self {
        let path = dir.join(SOURCES_FILE);
        let mut saved = match std::fs::read(&path) {
            Ok(bytes) => match serde_json::from_slice::<Saved>(&bytes) {
                Ok(s) => s,
                Err(e) => {
                    let aside = path.with_extension("json.unreadable");
                    let moved = std::fs::rename(&path, &aside);
                    tracing::error!(
                        file = %path.display(),
                        error = %e,
                        "The list of plugin sources in {} can't be read ({e}), so homeCore starts \
                         with no sources but its own; plugins installed from a source keep running \
                         and get no updates. The file was {}. Add the sources again in Settings, \
                         Plugins, Sources, or restore a backup",
                        path.display(),
                        match moved {
                            Ok(()) => format!("kept as {}", aside.display()),
                            Err(e) => format!("left where it is ({e})"),
                        }
                    );
                    Saved::default()
                }
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Saved::default(),
            Err(e) => {
                tracing::error!(
                    file = %path.display(),
                    error = %e,
                    "The list of plugin sources in {} can't be read ({e}), so homeCore starts \
                     with no sources but its own; plugins installed from a source keep running \
                     and get no updates. Fix the file's permissions and restart homeCore",
                    path.display()
                );
                Saved::default()
            }
        };

        // homecore.toml's sources: there while they are written there, with
        // the key written there, and what was learned of them kept.
        let mut declared_urls: Vec<String> = Vec::new();
        for d in declared {
            let url = match index_url(&d.url, policy) {
                Ok(u) => u,
                Err(p) => {
                    tracing::error!(
                        url = %clean(&d.url, 200),
                        "A source in homecore.toml ([[sources]] url = {:?}) is left out: {} {}",
                        clean(&d.url, 200),
                        p.message,
                        p.remedy
                    );
                    continue;
                }
            };
            if let Err(why) = fingerprint(&d.public_key) {
                tracing::error!(
                    %url,
                    "The source {url} in homecore.toml is left out: its public_key is not a key \
                     ({why}). Put the base64 key the source publishes as pubkey.txt there and \
                     restart homeCore"
                );
                continue;
            }
            declared_urls.push(url.clone());
            match saved.sources.iter_mut().find(|s| s.url == url) {
                Some(rec) => {
                    if rec.key.trim() != d.public_key.trim() {
                        // A new key in the file is the admin's word: start over.
                        rec.serial = None;
                        rec.seen.clear();
                        rec.accepted_at.clear();
                    }
                    rec.key = d.public_key.trim().to_string();
                    rec.enabled = d.enabled;
                    rec.declared = true;
                    if let Some(name) = &d.name {
                        rec.name = shown_name(name, &url);
                    }
                }
                None => {
                    let name = shown_name(d.name.as_deref().unwrap_or(""), &url);
                    let base = slug_of(&name);
                    let id = free_id(&saved, &base, "");
                    saved.sources.push(SourceRecord {
                        id,
                        url: url.clone(),
                        name,
                        description: String::new(),
                        rules: String::new(),
                        contact: String::new(),
                        index_id: String::new(),
                        key: d.public_key.trim().to_string(),
                        key_id: String::new(),
                        enabled: d.enabled,
                        added_at: chrono::Utc::now().to_rfc3339(),
                        added_by: "homecore.toml".into(),
                        declared: true,
                        serial: None,
                        seen: BTreeMap::new(),
                        accepted_at: String::new(),
                    });
                }
            }
        }
        // One taken out of the file is taken out here.
        let gone: Vec<SourceRecord> = saved
            .sources
            .iter()
            .filter(|s| s.declared && !declared_urls.contains(&s.url))
            .cloned()
            .collect();
        for rec in gone {
            tracing::info!(
                source = %rec.id,
                "The source {} ({}) is no longer in homecore.toml, so it is removed; plugins \
                 installed from it keep running and get no updates",
                rec.name,
                rec.url
            );
            forget(&mut saved, &rec.id);
        }

        // Each source starts with the list last accepted from it, so a source
        // that cannot be reached at start still has its plugins listed and
        // its withdrawals said.
        let live = saved
            .sources
            .iter()
            .map(|r| {
                let mut live = Live::new(r);
                live.index = kept_list(&path, r, policy).map(Arc::new);
                (r.id.clone(), live)
            })
            .collect();
        let sources = Self {
            path,
            policy,
            http: crate::registry::small_http_client(),
            inner: Mutex::new(Inner {
                saved,
                live,
                ..Default::default()
            }),
        };
        if !declared.is_empty() {
            let inner = sources.inner.lock().unwrap();
            if let Err(e) = sources.save(&inner.saved) {
                tracing::error!(
                    file = %sources.path.display(),
                    error = %e,
                    "The sources from homecore.toml could not be written to {} ({e}); they are \
                     used for this run, and what is learned of them is lost at the next start",
                    sources.path.display()
                );
            }
        }
        sources
    }

    fn save(&self, saved: &Saved) -> std::io::Result<()> {
        if let Some(dir) = self.path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let bytes = serde_json::to_vec_pretty(saved).map_err(std::io::Error::other)?;
        crate::config_writer::write_atomic(&self.path, &bytes)
    }

    /// Keep the list just accepted from a source beside the list of sources,
    /// signature and all, for the next start ([`kept_list`]). Failing to is
    /// said and is not a reason to refuse the list.
    fn keep_list(&self, rec: &SourceRecord, bytes: &[u8], sig: &[u8]) {
        let (list, sig_at) = kept_paths(&self.path, &rec.id);
        let wrote = list
            .parent()
            .map_or(Ok(()), std::fs::create_dir_all)
            .and_then(|()| crate::config_writer::write_atomic(&sig_at, sig))
            .and_then(|()| crate::config_writer::write_atomic(&list, bytes));
        if let Err(e) = wrote {
            tracing::warn!(
                source = %rec.id,
                file = %list.display(),
                error = %e,
                "Could not keep {}'s list in {} ({e}). It is used for this run; after a \
                 restart its plugins are listed again only once the source has been read. \
                 Check the folder's permissions and free space",
                rec.name,
                list.display()
            );
        }
    }

    /// Forget the kept list of a source that was removed.
    fn drop_list(&self, id: &str) {
        let (list, sig_at) = kept_paths(&self.path, id);
        for file in [list, sig_at] {
            match std::fs::remove_file(&file) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => tracing::warn!(
                    source = %id,
                    file = %file.display(),
                    error = %e,
                    "Could not delete {} ({e}), the kept list of a source that was removed. \
                     Nothing reads it now; delete it by hand",
                    file.display()
                ),
            }
        }
    }

    fn save_or(&self, saved: &Saved, what: &str) -> Result<(), Problem> {
        self.save(saved).map_err(|e| {
            tracing::error!(
                file = %self.path.display(),
                error = %e,
                "Could not write the list of plugin sources to {} ({e}) while {what}; nothing \
                 was changed. Check the folder's permissions and free space, then try again",
                self.path.display()
            );
            Problem::new(
                500,
                "not_saved",
                format!("homeCore could not write its list of sources ({e})."),
                "Nothing was changed. Check the disk and try again",
            )
        })
    }

    pub fn is_empty(&self) -> bool {
        self.inner.lock().unwrap().saved.sources.is_empty()
    }

    /// The ids of the sources, in the order they were added.
    pub fn ids(&self) -> Vec<String> {
        let inner = self.inner.lock().unwrap();
        inner.saved.sources.iter().map(|s| s.id.clone()).collect()
    }

    pub fn record(&self, id: &str) -> Option<SourceRecord> {
        let inner = self.inner.lock().unwrap();
        inner.saved.sources.iter().find(|s| s.id == id).cloned()
    }

    /// Every source as the app is given it.
    pub fn list(&self) -> Vec<Value> {
        let inner = self.inner.lock().unwrap();
        inner
            .saved
            .sources
            .iter()
            .map(|rec| view(rec, inner.live.get(&rec.id)))
            .collect()
    }

    pub fn view_of(&self, id: &str) -> Option<Value> {
        let inner = self.inner.lock().unwrap();
        inner
            .saved
            .sources
            .iter()
            .find(|s| s.id == id)
            .map(|rec| view(rec, inner.live.get(&rec.id)))
    }

    async fn fetch(&self, url: &str, at_most: u64, what: &str) -> Result<Vec<u8>, Problem> {
        crate::registry::fetch_capped(&self.http, url, at_most)
            .await
            .map_err(|e| {
                Problem::new(
                    502,
                    "unreachable",
                    format!("{what} could not be read from {url}: {}.", why_unread(&e)),
                    "homeCore tries again later; check the address and that this computer can \
                     reach it",
                )
            })
    }

    async fn fetch_key(&self, url: &str) -> Result<String, Problem> {
        let at = beside(url, "pubkey.txt");
        let bytes = self.fetch(&at, KEY_MAX, "The source's key").await?;
        let key = String::from_utf8_lossy(&bytes).trim().to_string();
        fingerprint(&key).map_err(|why| {
            Problem::new(
                502,
                "bad_key",
                format!("{at} does not hold a source's key: {why}."),
                "A source publishes its key as pubkey.txt beside its list; tell whoever runs \
                 the source",
            )
        })?;
        known_key(url, &key)?;
        Ok(key)
    }

    /// Read the source at an address and say what it is, changing nothing:
    /// what an admin is shown before adding it.
    pub async fn preview(&self, typed: &str) -> Result<Preview, Problem> {
        let url = index_url(typed, self.policy)?;
        if let Some(have) = self
            .inner
            .lock()
            .unwrap()
            .saved
            .sources
            .iter()
            .find(|s| s.url == url)
        {
            return Err(Problem::new(
                409,
                "already_added",
                format!("{} is already one of this homeCore's sources.", have.name),
                "Nothing to do",
            ));
        }
        let key = self.fetch_key(&url).await?;
        let bytes = self.fetch(&url, INDEX_MAX, "The source's list").await?;
        let sig = self
            .fetch(
                &format!("{url}.sig"),
                SIG_MAX,
                "The signature of the source's list",
            )
            .await?;
        let fp = fingerprint(&key).unwrap_or_default();
        // As a source not seen before: its own key, nothing accepted yet.
        let probe = SourceRecord {
            id: String::new(),
            url: url.clone(),
            name: "This source".into(),
            description: String::new(),
            rules: String::new(),
            contact: String::new(),
            index_id: String::new(),
            key: key.clone(),
            key_id: String::new(),
            enabled: true,
            added_at: String::new(),
            added_by: String::new(),
            declared: false,
            serial: None,
            seen: BTreeMap::new(),
            accepted_at: String::new(),
        };
        let index = verify_index(&probe, &bytes, &sig, self.policy, false).map_err(|mut p| {
            if p.code == "bad_signature" {
                p.message = format!(
                    "The list at {url} is not signed by the key published beside it, so it is \
                     not a source homeCore can check."
                );
                p.remedy = "Tell whoever runs the source".into();
            }
            p
        })?;
        let name = shown_name(&index.source.name, &url);
        let id = {
            let inner = self.inner.lock().unwrap();
            free_id(&inner.saved, &index.source.id, &fp)
        };
        let link = |l: &str| {
            if check_url(l, self.policy, None).is_ok() {
                l.to_string()
            } else {
                String::new()
            }
        };
        Ok(Preview {
            id,
            kind: kind_of(&url).to_string(),
            description: clean(&index.source.description, 300),
            rules: link(&index.source.rules),
            contact: clean(&index.source.contact, 200),
            key_id: clean(&index.source.key_id, 64),
            fingerprint_short: fingerprint_short(&fp),
            fingerprint: fp,
            plugins: index.plugins.len(),
            skipped: index.skipped.len(),
            statement: preview_statement(kind_of(&url), &name),
            name,
            url,
            key,
            index,
            raw: (bytes, sig),
        })
    }

    /// Add the source at an address, pinned to the key whose fingerprint the
    /// admin was shown and confirmed.
    pub async fn add(&self, typed: &str, confirmed: &str, by: &str) -> Result<Value, Problem> {
        let p = self.preview(typed).await?;
        if !p.fingerprint.eq_ignore_ascii_case(confirmed.trim()) {
            return Err(Problem::new(
                409,
                "key_not_confirmed",
                format!(
                    "The source's key is {} now, which is not the one that was confirmed.",
                    p.fingerprint_short
                ),
                "Look at the source again and confirm the key it shows",
            ));
        }
        let mut inner = self.inner.lock().unwrap();
        if inner.saved.sources.iter().any(|s| s.url == p.url) {
            return Err(Problem::new(
                409,
                "already_added",
                format!("{} is already one of this homeCore's sources.", p.name),
                "Nothing to do",
            ));
        }
        let id = free_id(&inner.saved, &p.index.source.id, &p.fingerprint);
        let rec = SourceRecord {
            id: id.clone(),
            url: p.url.clone(),
            name: p.name.clone(),
            description: p.description.clone(),
            rules: p.rules.clone(),
            contact: p.contact.clone(),
            index_id: p.index.source.id.clone(),
            key: p.key.clone(),
            key_id: p.key_id.clone(),
            enabled: true,
            added_at: chrono::Utc::now().to_rfc3339(),
            added_by: by.to_string(),
            declared: false,
            serial: p.index.source.serial,
            seen: p.index.high.clone(),
            accepted_at: chrono::Utc::now().to_rfc3339(),
        };
        inner.saved.sources.push(rec.clone());
        if let Err(e) = self.save_or(&inner.saved, "adding a source") {
            inner.saved.sources.retain(|s| s.id != id);
            return Err(e);
        }
        self.keep_list(&rec, &p.raw.0, &p.raw.1);
        let mut live = Live::new(&rec);
        live.index = Some(Arc::new(p.index));
        live.checked = Some(Instant::now());
        live.checked_at = rec.accepted_at.clone();
        let out = view(&rec, Some(&live));
        inner.live.insert(id.clone(), live);
        tracing::info!(
            source = %id,
            url = %rec.url,
            fingerprint = %p.fingerprint,
            "{by} added the plugin source {} ({}), pinned to the key {}; the Catalog now lists \
             its plugins, marked as not reviewed by homeCore",
            rec.name,
            rec.url,
            p.fingerprint_short
        );
        Ok(out)
    }

    /// Turn a source on or off. Off: nothing from it is listed or installed;
    /// what is installed keeps running.
    pub fn set_enabled(&self, id: &str, enabled: bool) -> Result<Value, Problem> {
        let mut inner = self.inner.lock().unwrap();
        let was = {
            let rec = find_mut(&mut inner.saved, id)?;
            if rec.declared {
                return Err(declared_problem(rec));
            }
            std::mem::replace(&mut rec.enabled, enabled)
        };
        if let Err(e) = self.save_or(&inner.saved, "turning a source on or off") {
            if let Ok(rec) = find_mut(&mut inner.saved, id) {
                rec.enabled = was;
            }
            return Err(e);
        }
        if let Some(live) = inner.live.get_mut(id) {
            // Read again when it is next wanted.
            live.checked = None;
        }
        let inner = &*inner;
        let rec = inner.saved.sources.iter().find(|s| s.id == id);
        Ok(rec.map(|r| view(r, inner.live.get(id))).unwrap_or_default())
    }

    /// Pin the key a source now signs with, after an admin confirmed its
    /// fingerprint. What was accepted under the old key no longer binds.
    pub async fn accept_key(&self, id: &str, confirmed: &str) -> Result<Value, Problem> {
        let rec = self.record(id).ok_or_else(|| not_found(id))?;
        if rec.declared {
            return Err(declared_problem(&rec));
        }
        let key = self.fetch_key(&rec.url).await?;
        let fp = fingerprint(&key).unwrap_or_default();
        if !fp.eq_ignore_ascii_case(confirmed.trim()) {
            return Err(Problem::new(
                409,
                "key_not_confirmed",
                format!(
                    "{}'s key is {} now, which is not the one that was confirmed.",
                    rec.name,
                    fingerprint_short(&fp)
                ),
                "Look at the source again and confirm the key it shows",
            ));
        }
        {
            let mut inner = self.inner.lock().unwrap();
            let before = {
                let r = find_mut(&mut inner.saved, id)?;
                let before = r.clone();
                r.key = key.clone();
                r.serial = None;
                r.seen.clear();
                before
            };
            if let Err(e) = self.save_or(&inner.saved, "confirming a source's new key") {
                if let Ok(r) = find_mut(&mut inner.saved, id) {
                    *r = before;
                }
                return Err(e);
            }
            let rec = inner.saved.sources.iter().find(|s| s.id == id).cloned();
            if let Some(rec) = rec {
                inner.live.insert(id.to_string(), Live::new(&rec));
            }
        }
        tracing::warn!(
            source = %id,
            fingerprint = %fp,
            "An admin confirmed a new key for the plugin source {} ({}): it is now pinned to {}; \
             its list is read again with that key",
            rec.name,
            rec.url,
            fingerprint_short(&fp)
        );
        // The answer says how the read went, as a refresh's does.
        if let Err(p) = self.refresh(id, true).await {
            tracing::warn!(source = %id, "After the new key, {}'s list could not be used: {p}", rec.name);
        }
        self.view_of(id).ok_or_else(|| not_found(id))
    }

    /// Remove a source. Plugins installed from it stay, and stop updating.
    pub fn remove(&self, id: &str) -> Result<SourceRecord, Problem> {
        let mut inner = self.inner.lock().unwrap();
        let rec = find_mut(&mut inner.saved, id)?.clone();
        if rec.declared {
            return Err(declared_problem(&rec));
        }
        let before_removed = inner.saved.removed.len();
        forget(&mut inner.saved, id);
        if let Err(e) = self.save_or(&inner.saved, "removing a source") {
            inner.saved.removed.truncate(before_removed);
            inner.saved.sources.push(rec);
            return Err(e);
        }
        inner.live.remove(id);
        self.drop_list(id);
        Ok(rec)
    }

    /// Read one source's index now. An index that fails a check is not used:
    /// the last good one stays, and the problem is kept and logged.
    pub async fn refresh(&self, id: &str, accept_changed: bool) -> Result<(), Problem> {
        let rec = self.record(id).ok_or_else(|| not_found(id))?;
        let fetched = async {
            let bytes = self.fetch(&rec.url, INDEX_MAX, "The source's list").await?;
            let sig = self
                .fetch(
                    &format!("{}.sig", rec.url),
                    SIG_MAX,
                    "The signature of the source's list",
                )
                .await?;
            Ok::<_, Problem>((bytes, sig))
        }
        .await;
        let mut new_key = None;
        // The list and its signature as fetched, when the list is accepted.
        let mut raw: Option<(Vec<u8>, Vec<u8>)> = None;
        let result = match fetched {
            Err(p) => Err(p),
            Ok((bytes, sig)) => {
                let checked = match verify_index(&rec, &bytes, &sig, self.policy, accept_changed) {
                    Ok(idx) => Ok(idx),
                    Err(p) if p.code == "bad_signature" => {
                        // Tampered with, or the source has a new key? Its
                        // published key says which.
                        match self.fetch_key(&rec.url).await {
                            Ok(key) if key != rec.key => {
                                let mut probe = rec.clone();
                                probe.key = key.clone();
                                if verify_index(&probe, &bytes, &sig, self.policy, true).is_ok() {
                                    let fp = fingerprint(&key).unwrap_or_default();
                                    new_key = Some(key);
                                    Err(Problem::new(
                                        502,
                                        "key_changed",
                                        format!(
                                            "{} now signs its list with another key ({}), not \
                                             the one an admin confirmed.",
                                            rec.name,
                                            fingerprint_short(&fp)
                                        ),
                                        "Nothing new from it is used until an admin confirms \
                                         the new key in Settings, Plugins, Sources. Do that only \
                                         if whoever runs the source says the key changed",
                                    ))
                                } else {
                                    Err(p)
                                }
                            }
                            _ => Err(p),
                        }
                    }
                    Err(p) => Err(p),
                };
                if checked.is_ok() {
                    raw = Some((bytes, sig));
                }
                checked
            }
        };

        let now = chrono::Utc::now().to_rfc3339();
        let mut inner = self.inner.lock().unwrap();
        // Removed while it was being read.
        if !inner.saved.sources.iter().any(|s| s.id == id) {
            return Err(not_found(id));
        }
        match result {
            Ok(idx) => {
                for (pid, why) in &idx.skipped {
                    tracing::warn!(
                        source = %id,
                        plugin_id = %pid,
                        "{}'s entry for {pid} is left out of the Catalog: {why}. The rest of \
                         the source is listed; whoever runs the source has to put the entry right",
                        rec.name
                    );
                }
                let before = inner.saved.sources.iter().find(|s| s.id == id).cloned();
                if let Ok(r) = find_mut(&mut inner.saved, id) {
                    r.serial = idx.source.serial;
                    if accept_changed {
                        r.seen = idx.high.clone();
                    } else {
                        for (pid, v) in &idx.high {
                            r.seen.insert(pid.clone(), v.clone());
                        }
                    }
                    if r.index_id.is_empty() {
                        r.index_id = idx.source.id.clone();
                    }
                    r.accepted_at = now.clone();
                    if !r.declared || r.name.is_empty() {
                        r.name = shown_name(&idx.source.name, &r.url);
                    }
                    r.description = clean(&idx.source.description, 300);
                    r.rules = if check_url(&idx.source.rules, self.policy, None).is_ok() {
                        idx.source.rules.clone()
                    } else {
                        String::new()
                    };
                    r.contact = clean(&idx.source.contact, 200);
                    r.key_id = clean(&idx.source.key_id, 64);
                }
                // What was accepted must be kept, or the next start would
                // take an older list: without it the list is not used.
                if let Err(e) =
                    self.save_or(&inner.saved, "keeping how far a source's list has got")
                {
                    if let (Some(b), Ok(r)) = (before, find_mut(&mut inner.saved, id)) {
                        *r = b;
                    }
                    if let Some(live) = inner.live.get_mut(id) {
                        live.problem = Some(e.clone());
                        live.checked = Some(Instant::now());
                        live.checked_at = now;
                    }
                    return Err(e);
                }
                let live = inner
                    .live
                    .entry(id.to_string())
                    .or_insert_with(|| Live::new(&rec));
                if live.problem.is_some() {
                    tracing::info!(
                        source = %id,
                        "{}'s list is good again: {} plugins",
                        rec.name,
                        idx.plugins.len()
                    );
                }
                live.index = Some(Arc::new(idx));
                live.checked = Some(Instant::now());
                live.checked_at = now;
                live.problem = None;
                live.new_key = None;
                if let (Some((bytes, sig)), Some(kept)) =
                    (&raw, inner.saved.sources.iter().find(|s| s.id == id))
                {
                    self.keep_list(kept, bytes, sig);
                }
                Ok(())
            }
            Err(p) => {
                let live = inner
                    .live
                    .entry(id.to_string())
                    .or_insert_with(|| Live::new(&rec));
                // Said once per problem, not at every try.
                if live.problem.as_ref().map(|q| &q.code) != Some(&p.code) {
                    tracing::warn!(
                        source = %id,
                        url = %rec.url,
                        code = %p.code,
                        "The plugin source {} ({}) is not usable: {} {}. {}",
                        rec.name,
                        rec.url,
                        p.message,
                        p.remedy,
                        if live.index.is_some() {
                            "Its last good list is still shown."
                        } else {
                            "Nothing from it is shown."
                        }
                    );
                }
                live.problem = Some(p.clone());
                live.new_key = new_key;
                live.checked = Some(Instant::now());
                live.checked_at = now;
                Err(p)
            }
        }
    }

    /// Read every source that is on and was last read longer than `older`
    /// ago. Each failure is the source's own; none stops the others.
    pub async fn refresh_due(&self, older: Duration) {
        let due: Vec<String> = {
            let inner = self.inner.lock().unwrap();
            inner
                .saved
                .sources
                .iter()
                .filter(|s| s.enabled)
                .filter(|s| {
                    inner
                        .live
                        .get(&s.id)
                        .and_then(|l| l.checked)
                        .is_none_or(|at| at.elapsed() >= older)
                })
                .map(|s| s.id.clone())
                .collect()
        };
        for id in due {
            // Kept and logged by `refresh`.
            let _problem_kept_on_the_source = self.refresh(&id, false).await;
        }
    }

    /// Remember the ids homeCore's own registry lists, and the interpreters
    /// and engines it has for plugin runtimes.
    pub fn note_official(&self, official: &RegistryIndex) {
        let mut inner = self.inner.lock().unwrap();
        inner.official_ids = Some(official.plugins.iter().map(|p| p.id.clone()).collect());
        inner.managed = Some(Arc::new(Managed {
            index: RegistryIndex {
                schema: official.schema.clone(),
                plugins: Vec::new(),
                interpreters: official.interpreters.clone(),
                engines: official.engines.clone(),
            },
        }));
    }

    /// Keep a package that was downloaded and checked for a runtime, until
    /// the runtime asks for it.
    pub fn keep_checked(&self, sha256: &str, file: tempfile::NamedTempFile) {
        let mut inner = self.inner.lock().unwrap();
        inner
            .checked
            .retain(|_, (_, at)| at.elapsed() < CHECKED_FOR);
        inner.checked.insert(
            sha256.to_ascii_lowercase(),
            (Arc::new(file), std::time::Instant::now()),
        );
    }

    /// Forget every kept package, as time does.
    #[cfg(test)]
    pub(crate) fn drop_checked(&self) {
        self.inner.lock().unwrap().checked.clear();
    }

    /// A package kept by [`Self::keep_checked`], if it is still here.
    pub fn checked(&self, sha256: &str) -> Option<Arc<tempfile::NamedTempFile>> {
        let mut inner = self.inner.lock().unwrap();
        inner
            .checked
            .retain(|_, (_, at)| at.elapsed() < CHECKED_FOR);
        inner
            .checked
            .get(&sha256.to_ascii_lowercase())
            .map(|(f, _)| f.clone())
    }

    /// The package of a plugin placed on a runtime from a source, to hand to
    /// that runtime: found again in the source's signed index as it is now,
    /// by the sha256 it was placed with. Refused when the source is gone or
    /// off, or no longer lists that package, or has withdrawn it: a runtime
    /// is never handed what its source no longer stands behind.
    ///
    /// One file may be listed once for each CPU it runs on (a Node.js package
    /// is the same bytes everywhere), so the entry for `arch`, the runtime's
    /// own, is the one answered when there is one.
    pub async fn placed_package(
        &self,
        source: &str,
        package: &str,
        version: &str,
        sha256: &str,
        arch: &str,
    ) -> Result<(Arc<RegistryClient>, ArtifactRef, ListedAsks), Problem> {
        let gone = |why: String| {
            Problem::new(
                409,
                SOURCE_GONE,
                why,
                "What already runs keeps running. Add or turn on the source in Settings, \
                 Plugins, Sources, or remove the plugin",
            )
        };
        let Some(source_id) = source_id_of(source) else {
            return Err(gone(format!("{package} is not from a source.")));
        };
        let Some(rec) = self.record(source_id) else {
            return Err(gone(format!(
                "The source {package} came from ({source_id}) was removed from homeCore, so its \
                 package is not handed to a runtime."
            )));
        };
        if !rec.enabled {
            return Err(gone(format!(
                "{} is turned off, so the package of {package} is not handed to a runtime.",
                rec.name
            )));
        }
        let have = |me: &Self| {
            let inner = me.inner.lock().unwrap();
            inner
                .live
                .get(source_id)
                .and_then(|l| l.index.clone().map(|i| (i, l.client.clone())))
        };
        let (idx, client) = match have(self) {
            Some(x) => x,
            None => {
                self.refresh(source_id, false).await?;
                have(self).ok_or_else(|| not_found(source_id))?
            }
        };
        let Some(p) = idx.plugin(package) else {
            return Err(Problem::new(
                409,
                "not_listed",
                format!(
                    "{} no longer lists {package}, so its package is not handed to a runtime.",
                    rec.name
                ),
                "What already runs keeps running. Remove the plugin, or ask the source",
            ));
        };
        if p.withdrawn.is_some() || p.withdrawn_versions.contains_key(version) {
            return Err(Problem::new(
                409,
                WITHDRAWN,
                format!(
                    "{} withdrew {} {version}, so it is not installed anew on a runtime.",
                    rec.name, p.plugin.name
                ),
                "What already runs keeps running. Update it if the Catalog has a newer \
                 version, or remove it",
            ));
        }
        let art = p
            .plugin
            .version(version)
            .and_then(|v| {
                let same = || {
                    v.artifacts
                        .iter()
                        .filter(|a| !a.is_native() && a.sha256.eq_ignore_ascii_case(sha256))
                };
                same()
                    .find(|a| a.arch == arch)
                    .or_else(|| same().next())
                    .map(|a| (a.clone(), v.asks.clone().unwrap_or_default()))
            })
            .ok_or_else(|| {
                Problem::new(
                    409,
                    "not_listed",
                    format!(
                        "{} no longer lists the package {package} {version} was installed \
                         from (sha256 {}), so it is not handed to a runtime.",
                        rec.name,
                        clean(sha256, 64)
                    ),
                    "Update the plugin from the Catalog, or remove it",
                )
            })?;
        Ok((client, art.0, art.1))
    }

    /// Every plugin the sources offer on this computer, in the order the
    /// sources were added, and the ones hidden with the reason.
    pub fn catalog(&self, core: &str) -> (Vec<Value>, Vec<Value>) {
        let inner = self.inner.lock().unwrap();
        let (mut entries, mut hidden) = (Vec::new(), Vec::new());
        let mut first: HashMap<String, String> = HashMap::new();
        for rec in inner.saved.sources.iter().filter(|s| s.enabled) {
            let Some(idx) = inner.live.get(&rec.id).and_then(|l| l.index.clone()) else {
                continue;
            };
            for p in &idx.plugins {
                let id = &p.plugin.id;
                let hide = |code: &str, reason: String| {
                    json!({
                        "id": id,
                        "name": p.plugin.name,
                        // Still said of one installed here, whose page
                        // would otherwise lose what the plugin is.
                        "description": p.plugin.description,
                        "source": { "id": rec.id, "name": rec.name },
                        "code": code,
                        "reason": reason,
                    })
                };
                if inner.official_ids.as_ref().is_some_and(|o| o.contains(id)) {
                    hidden.push(hide(
                        "official_id",
                        format!(
                            "homeCore's own source has a plugin with the id {id}, so that one is \
                             shown and this one is not"
                        ),
                    ));
                    continue;
                }
                if let Some(other) = first.get(id) {
                    hidden.push(hide(
                        "other_source",
                        format!(
                            "{other} was added first and has a plugin with the id {id}, so that \
                             one is shown and this one is not"
                        ),
                    ));
                    continue;
                }
                first.insert(id.clone(), rec.name.clone());
                let managed = inner.managed.as_deref();
                let installable = installable(p, managed);
                if installable.is_empty() && p.withdrawn.is_none() {
                    // Nothing left because the source took every version
                    // back is not "nothing for this computer".
                    hidden.push(match all_withdrawn(p) {
                        Some(w) => hide(
                            "all_withdrawn",
                            format!(
                                "{} withdrew every version of {}{}",
                                rec.name,
                                p.plugin.name,
                                withdrawn_words(w)
                            ),
                        ),
                        None => hide("no_build", no_build_reason(p)),
                    });
                    continue;
                }
                entries.push(entry(rec, p, &installable, core, managed));
            }
        }
        (entries, hidden)
    }

    /// One source's client and the icons it lists for a plugin.
    pub fn icons_of(
        &self,
        source_id: &str,
        plugin_id: &str,
    ) -> Option<(Arc<RegistryClient>, Option<IconRef>, Option<IconRef>)> {
        let inner = self.inner.lock().unwrap();
        let rec = inner.saved.sources.iter().find(|s| s.id == source_id)?;
        if !rec.enabled {
            return None;
        }
        let live = inner.live.get(source_id)?;
        let p = live.index.as_ref()?.plugin(plugin_id)?;
        Some((
            live.client.clone(),
            p.plugin.icon.clone(),
            p.plugin.icon_dark.clone(),
        ))
    }

    /// A source plugin's publisher as a person reads it: the repo as the
    /// source spells it and the source by its name, while homeCore still has
    /// the source (on or off); else as the pin alone says it.
    pub fn describe_publisher(&self, pinned: &str) -> String {
        let Some((source_id, who)) = pinned.split_once(':') else {
            return crate::plugin_install::describe_publisher(pinned);
        };
        let who = who.strip_prefix("community:").unwrap_or(who);
        let inner = self.inner.lock().unwrap();
        let name = inner
            .saved
            .sources
            .iter()
            .find(|s| s.id == source_id)
            .map(|s| s.name.clone());
        let repo = inner
            .live
            .get(source_id)
            .and_then(|l| l.index.as_ref())
            .and_then(|i| i.plugins.iter().find(|p| p.repo.eq_ignore_ascii_case(who)))
            .map(|p| p.repo.clone());
        crate::plugin_install::describe_publisher_as(pinned, name.as_deref(), repo.as_deref())
    }

    /// The source whose entry for `plugin_id` the Catalog shows, if any.
    pub fn shown_in(&self, plugin_id: &str) -> Option<String> {
        let inner = self.inner.lock().unwrap();
        if inner
            .official_ids
            .as_ref()
            .is_some_and(|o| o.contains(plugin_id))
        {
            return None;
        }
        inner
            .saved
            .sources
            .iter()
            .filter(|s| s.enabled)
            .find(|s| {
                inner
                    .live
                    .get(&s.id)
                    .and_then(|l| l.index.as_ref())
                    .is_some_and(|i| i.plugin(plugin_id).is_some())
            })
            .map(|s| s.id.clone())
    }

    /// Check that `plugin_id` can be installed from the source `source_id`,
    /// and say from where. The source's index is read fresh. `official` is
    /// homeCore's own registry as just read, when there is one.
    pub async fn resolve(
        &self,
        source_id: &str,
        plugin_id: &str,
        version: Option<&str>,
        core: &str,
    ) -> Result<Resolved, Problem> {
        let rec = self.record(source_id).ok_or_else(|| not_found(source_id))?;
        if !rec.enabled {
            return Err(Problem::new(
                409,
                "source_off",
                format!(
                    "{} is turned off, so nothing is installed from it.",
                    rec.name
                ),
                "Turn the source on in Settings, Plugins, Sources",
            ));
        }
        self.refresh(source_id, false).await.map_err(|mut p| {
            p.message = format!("Nothing was installed. {}", p.message);
            p
        })?;
        let (idx, client, official, earlier, managed) = {
            let inner = self.inner.lock().unwrap();
            let live = inner
                .live
                .get(source_id)
                .ok_or_else(|| not_found(source_id))?;
            let earlier = inner
                .saved
                .sources
                .iter()
                .take_while(|s| s.id != source_id)
                .filter(|s| s.enabled)
                .find(|s| {
                    inner
                        .live
                        .get(&s.id)
                        .and_then(|l| l.index.as_ref())
                        .is_some_and(|i| i.plugin(plugin_id).is_some())
                })
                .map(|s| s.name.clone());
            (
                live.index.clone().ok_or_else(|| not_found(source_id))?,
                live.client.clone(),
                inner
                    .official_ids
                    .as_ref()
                    .is_some_and(|o| o.contains(plugin_id)),
                earlier,
                inner.managed.clone(),
            )
        };
        let Some(p) = idx.plugin(plugin_id) else {
            let why = idx
                .skipped
                .iter()
                .find(|(id, _)| id == plugin_id)
                .map(|(_, why)| format!(" Its entry there is left out: {why}."))
                .unwrap_or_default();
            return Err(Problem::new(
                404,
                "not_listed",
                format!("{} does not list {plugin_id}.{why}", rec.name),
                "Look in the Catalog for what the source offers",
            ));
        };
        if official {
            return Err(Problem::new(
                409,
                "official_id",
                format!(
                    "{plugin_id} is the id of a plugin in homeCore's own source, so {}'s plugin \
                     of that id is not installed.",
                    rec.name
                ),
                "Install homeCore's own from the Catalog",
            ));
        }
        if let Some(other) = earlier {
            return Err(Problem::new(
                409,
                "other_source",
                format!(
                    "{other} was added first and has a plugin with the id {plugin_id}, so \
                     {}'s is not installed.",
                    rec.name
                ),
                format!("Install the one from {other}, or remove that source first"),
            ));
        }
        let said = |w: &Withdrawn| {
            let mut s = String::new();
            if !w.date.is_empty() {
                s.push_str(&format!(" on {}", w.date));
            }
            if !w.reason.is_empty() {
                s.push_str(&format!(": {}", w.reason));
            }
            s
        };
        if let Some(w) = &p.withdrawn {
            return Err(Problem::new(
                409,
                WITHDRAWN,
                format!("{} withdrew {}{}", rec.name, p.plugin.name, said(w)),
                "It is not installed. Look for another plugin that does the same",
            ));
        }
        if let Some(w) = version.and_then(|v| p.withdrawn_versions.get(v)) {
            return Err(Problem::new(
                409,
                WITHDRAWN,
                format!(
                    "{} withdrew version {} of {}{}",
                    rec.name,
                    version.unwrap_or_default(),
                    p.plugin.name,
                    said(w)
                ),
                "It is not installed. Install another version",
            ));
        }
        let offered = installable(p, managed.as_deref());
        let pv = match version {
            Some(v) => match offered.iter().find(|pv| pv.version == v) {
                Some(pv) => (*pv).clone(),
                None => {
                    let (code, why) = if p.plugin.version(v).is_some() {
                        (
                            "no_build",
                            format!(
                                "Version {v} of {} in {} cannot be installed here: {}.",
                                p.plugin.name,
                                rec.name,
                                no_build_reason(p)
                            ),
                        )
                    } else {
                        (
                            "not_listed",
                            format!(
                                "Version {v} of {} is not listed in {}.",
                                p.plugin.name, rec.name
                            ),
                        )
                    };
                    return Err(Problem::new(
                        422,
                        code,
                        why,
                        "Install a version the Catalog offers",
                    ));
                }
            },
            None => {
                let newest = |list: Vec<&&PluginVersion>| {
                    list.into_iter()
                        .reduce(|a, b| {
                            if compare_versions(&b.version, &a.version)
                                == std::cmp::Ordering::Greater
                            {
                                b
                            } else {
                                a
                            }
                        })
                        .map(|pv| (*pv).clone())
                };
                match newest(offered.iter().filter(|pv| pv.runs_on(core)).collect()) {
                    Some(pv) => pv,
                    None => match newest(offered.iter().collect()) {
                        Some(pv) => pv,
                        None => {
                            if let Some(w) = all_withdrawn(p) {
                                return Err(Problem::new(
                                    409,
                                    WITHDRAWN,
                                    format!(
                                        "{} withdrew every version of {}{}",
                                        rec.name,
                                        p.plugin.name,
                                        withdrawn_words(w)
                                    ),
                                    "It is not installed. Look for another plugin that does \
                                     the same",
                                ));
                            }
                            return Err(Problem::new(
                                422,
                                "no_build",
                                format!("{} in {}.", no_build_reason(p), rec.name),
                                "Ask its author for one",
                            ));
                        }
                    },
                }
            }
        };
        if !pv.runs_on(core) {
            return Err(Problem::new(
                422,
                "needs_newer_core",
                format!(
                    "{} {} needs homeCore {} or later; this is {core}.",
                    p.plugin.name, pv.version, pv.min_core
                ),
                "Update homeCore first, or install an older version",
            ));
        }
        // What the index does not say it asks for, it does not get.
        let asks = pv.asks.clone().unwrap_or_default();
        let publisher = pin(&rec.id, &p.publisher);
        Ok(Resolved {
            source_id: rec.id.clone(),
            source_name: rec.name.clone(),
            source_kind: kind_of(&rec.url),
            name: p.plugin.name.clone(),
            origin: InstallOrigin {
                source: record_source(&rec.id),
                publisher,
                expected_id: Some(plugin_id.to_string()),
                listed_asks: Some(asks.clone()),
            },
            single: p.plugin.single_instance,
            topics: p.plugin.topics.clone(),
            code: p.code.clone(),
            license: p.license.clone(),
            repo: p.repo.clone(),
            asks,
            native: pv
                .artifact_for(std::env::consts::OS, std::env::consts::ARCH)
                .cloned(),
            runs: runs(&pv, managed.as_deref()),
            managed,
            version: pv,
            client,
        })
    }

    /// What to say on each installed plugin that came from a source: that it
    /// was withdrawn, or that its source is gone. By plugin id.
    pub fn plugin_notices(&self, records: &[Held]) -> HashMap<String, Vec<PluginNotice>> {
        let mut inner = self.inner.lock().unwrap();
        let managed = inner.managed.clone();
        let mut out: HashMap<String, Vec<PluginNotice>> = HashMap::new();
        for r in records {
            let Some(source_id) = source_id_of(&r.source) else {
                continue;
            };
            let rec = inner.saved.sources.iter().find(|s| s.id == source_id);
            let notice = match rec {
                None => Some(
                    PluginNotice::info(
                        SOURCE_GONE,
                        "The source this plugin came from was removed from homeCore, so it gets \
                         no updates and homeCore can no longer tell if it is withdrawn.",
                    )
                    .with_remedy(
                        "It keeps running. Add the source again in Settings, Plugins, Sources, or \
                         remove the plugin",
                    ),
                ),
                Some(rec) if !rec.enabled => Some(
                    PluginNotice::info(
                        SOURCE_GONE,
                        format!(
                            "{} is turned off, so this plugin gets no updates and homeCore can \
                             no longer tell if it is withdrawn.",
                            rec.name
                        ),
                    )
                    .with_remedy(
                        "It keeps running. Turn the source on in Settings, Plugins, Sources",
                    ),
                ),
                Some(rec) => inner
                    .live
                    .get(source_id)
                    .and_then(|l| l.index.as_ref())
                    .and_then(|idx| idx.plugin(&r.package))
                    .and_then(|p| {
                        let said = |w: &Withdrawn| {
                            let on = if w.date.is_empty() {
                                String::new()
                            } else {
                                format!(" on {}", w.date)
                            };
                            let why = if w.reason.is_empty() {
                                " and gave no reason.".to_string()
                            } else {
                                format!(": {}", w.reason)
                            };
                            format!("{on}{why}")
                        };
                        if let Some(w) = &p.withdrawn {
                            Some(
                                PluginNotice::warning(
                                    WITHDRAWN,
                                    format!("{} withdrew this plugin{}", rec.name, said(w)),
                                )
                                .with_remedy(
                                    "homeCore has not stopped or removed it. Remove it if the \
                                     reason matters to you",
                                ),
                            )
                        } else {
                            p.withdrawn_versions.get(&r.version).map(|w| {
                                PluginNotice::warning(
                                    WITHDRAWN,
                                    format!(
                                        "{} withdrew version {} of this plugin{}",
                                        rec.name,
                                        r.version,
                                        said(w)
                                    ),
                                )
                                .with_remedy(
                                    withdrawn_version_remedy(p, &r.version, managed.as_deref()),
                                )
                            })
                        }
                    }),
            };
            if let Some(n) = notice {
                out.entry(r.id.clone()).or_default().push(n);
            }
        }
        // Each said in the log once, when it starts and when it ends.
        let now: HashMap<String, Vec<String>> = out
            .iter()
            .map(|(id, ns)| (id.clone(), ns.iter().map(|n| n.message.clone()).collect()))
            .collect();
        for (id, messages) in &now {
            if inner.noted.get(id) != Some(messages) {
                for (m, n) in messages.iter().zip(&out[id]) {
                    tracing::warn!(
                        plugin_id = %id,
                        code = %n.code,
                        "About the installed plugin {id}: {m} {}",
                        n.remedy.as_deref().unwrap_or_default()
                    );
                }
            }
        }
        for id in inner.noted.keys().filter(|id| !now.contains_key(*id)) {
            tracing::info!(plugin_id = %id, "The source notice on {id} no longer holds and is cleared");
        }
        inner.noted = now;
        out
    }
}

/// Why a fetch failed, in a sentence's worth: what happened and the system's
/// own word for it, without the address said again at every layer.
fn why_unread(e: &anyhow::Error) -> String {
    let cause = e.root_cause().to_string();
    match e.downcast_ref::<reqwest::Error>() {
        Some(r) if r.is_timeout() => "it did not answer in time".into(),
        Some(r) if r.is_connect() => format!("nothing answered there ({cause})"),
        Some(r) => match r.status() {
            Some(status) => format!("it answered {status}"),
            None => cause,
        },
        None => cause,
    }
}

/// Where a source's last accepted list and its signature are kept: a folder
/// beside the list of sources (`sources.json`).
fn kept_paths(sources_file: &Path, id: &str) -> (PathBuf, PathBuf) {
    let dir = sources_file
        .parent()
        .unwrap_or(Path::new("."))
        .join("source-lists");
    (
        dir.join(format!("{id}.index.json")),
        dir.join(format!("{id}.index.json.sig")),
    )
}

/// The list last accepted from a source, read back at start and checked as a
/// fetched one is: against the source's pinned key and how far its list had
/// got. `None`, with the reason logged, when there is none that passes.
fn kept_list(sources_file: &Path, rec: &SourceRecord, policy: Policy) -> Option<SourceIndex> {
    let (list, sig_at) = kept_paths(sources_file, &rec.id);
    let bytes = match std::fs::read(&list) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
        Err(e) => {
            tracing::warn!(
                source = %rec.id,
                file = %list.display(),
                error = %e,
                "{}'s kept list in {} can't be read ({e}), so its plugins are listed once the \
                 source has been read again",
                rec.name,
                list.display()
            );
            return None;
        }
    };
    let sig = std::fs::read(&sig_at).unwrap_or_default();
    match verify_index(rec, &bytes, &sig, policy, false) {
        Ok(idx) => Some(idx),
        Err(p) => {
            tracing::warn!(
                source = %rec.id,
                file = %list.display(),
                code = %p.code,
                "{}'s kept list in {} is not used: {} Its plugins are listed once the source \
                 has been read again",
                rec.name,
                list.display(),
                p.message
            );
            None
        }
    }
}

/// What to do about an installed version its source withdrew: the version to
/// move to, named, when the source still lists one this computer can run.
fn withdrawn_version_remedy(
    p: &SourcePlugin,
    installed: &str,
    managed: Option<&Managed>,
) -> String {
    use crate::registry::compare_versions;
    let best = installable(p, managed)
        .into_iter()
        .max_by(|a, b| compare_versions(&a.version, &b.version));
    let next = match best {
        Some(v) if compare_versions(&v.version, installed).is_gt() => {
            format!("Update it to {}, or remove it", v.version)
        }
        Some(v) => format!(
            "The source lists no newer version: install {} from the Catalog in its place, or \
             remove it",
            v.version
        ),
        None => "The source lists no other version for this computer: remove it if the reason \
                 matters to you"
            .to_string(),
    };
    format!("homeCore has not stopped or removed it. {next}")
}

/// The versions of a source's plugin that can be installed here: not
/// withdrawn, with a package homeCore itself can run on this computer or one
/// for a plugin runtime that homeCore has an interpreter for.
fn installable<'a>(p: &'a SourcePlugin, managed: Option<&Managed>) -> Vec<&'a PluginVersion> {
    if p.withdrawn.is_some() {
        return Vec::new();
    }
    p.plugin
        .versions
        .iter()
        .filter(|v| !p.withdrawn_versions.contains_key(&v.version))
        .filter(|v| {
            let r = runs(v, managed);
            r.native || !r.runtimes.is_empty()
        })
        .collect()
}

/// The newest version's withdrawal, when its source took back every version
/// it lists of a plugin (and not the plugin as a whole).
fn all_withdrawn(p: &SourcePlugin) -> Option<&Withdrawn> {
    let versions = &p.plugin.versions;
    if versions.is_empty()
        || !versions
            .iter()
            .all(|v| p.withdrawn_versions.contains_key(&v.version))
    {
        return None;
    }
    versions
        .iter()
        .map(|v| v.version.as_str())
        .reduce(|a, b| {
            if compare_versions(b, a) == std::cmp::Ordering::Greater {
                b
            } else {
                a
            }
        })
        .and_then(|v| p.withdrawn_versions.get(v))
}

/// " on 2027-01-03: It bricks dimmers", as much of it as the source gave.
fn withdrawn_words(w: &Withdrawn) -> String {
    let mut s = String::new();
    if !w.date.is_empty() {
        s.push_str(&format!(" on {}", w.date));
    }
    if !w.reason.is_empty() {
        s.push_str(&format!(": {}", w.reason));
    }
    s
}

/// Why a source's plugin has nothing that can be installed here, in words.
fn no_build_reason(p: &SourcePlugin) -> String {
    let mut kinds: Vec<&str> = p
        .plugin
        .versions
        .iter()
        .flat_map(|v| v.runtime_kinds())
        .collect();
    kinds.sort();
    kinds.dedup();
    let here = format!("{} {}", std::env::consts::OS, std::env::consts::ARCH);
    if kinds.is_empty() {
        format!(
            "{} has no version for this computer ({here}), and none for a plugin runtime",
            p.plugin.name
        )
    } else {
        format!(
            "{} has no version for this computer ({here}), and its builds for the {} runtime \
             are for an interpreter homeCore does not have",
            p.plugin.name,
            kinds.join(" and ")
        )
    }
}

/// What the person installing a source's plugin is told, and agrees to.
pub fn risk_statement(plugin: &str, source: &str, asks: &ListedAsks, on: Option<&str>) -> String {
    let mut more: Vec<String> = asks.listen.iter().map(|p| format!("port {p}")).collect();
    more.extend(asks.devices.iter().cloned());
    let asked = if more.is_empty() {
        "It asks for nothing else.".to_string()
    } else {
        format!("It also asks for: {}.", more.join(", "))
    };
    let kept = match on {
        None => "homeCore keeps it to its own folder, so it cannot read homeCore's settings, \
                 your passwords or other plugins."
            .to_string(),
        Some(runtime) => format!(
            "It runs on the plugin runtime {runtime}, which keeps it to its own folder there, \
             so it cannot read the runtime's key to homeCore or the other plugins on it."
        ),
    };
    format!(
        "{plugin} comes from {source}. It is not made or reviewed by homeCore. {kept} It can \
         reach your network and the internet. {asked}"
    )
}

/// A source's plugin as the Catalog is given it.
fn entry(
    rec: &SourceRecord,
    p: &SourcePlugin,
    installable: &[&PluginVersion],
    core: &str,
    managed: Option<&Managed>,
) -> Value {
    let mut listed = p.plugin.clone();
    listed.versions = installable.iter().map(|v| (*v).clone()).collect();
    // Only what can run here is listed: the package for this computer, and
    // builds for an interpreter homeCore has. A client matches these against
    // the runtimes, and a package for another computer would read as "runs
    // on homeCore itself".
    for v in &mut listed.versions {
        v.artifacts.retain(|a| {
            if a.is_native() {
                a.os == std::env::consts::OS && a.arch == std::env::consts::ARCH
            } else {
                managed.is_none_or(|m| m.has_interpreter(a))
            }
        });
    }
    let newest = listed.latest_for(core).or_else(|| listed.latest());
    let asks = newest.and_then(|v| v.asks.clone()).unwrap_or_default();
    let where_it_runs = newest.map(|v| runs(v, managed)).unwrap_or_default();
    let mut e = json!(listed);
    e["runs"] = json!(where_it_runs);
    e["source"] = json!({ "id": rec.id, "name": rec.name, "kind": kind_of(&rec.url) });
    e["reviewed"] = json!(false);
    e["publisher"] = json!(pin(&rec.id, &p.publisher));
    e["author"] = json!(p.repo.split('/').next().unwrap_or_default());
    e["repo"] = json!(p.repo);
    e["source_code"] = json!(p.code);
    e["license"] = json!(p.license);
    e["contact"] = json!(p.contact);
    e["listed"] = json!(p.listed);
    e["asks"] = json!(asks);
    e["withdrawn"] = json!(p.withdrawn);
    e["withdrawn_versions"] = json!(p.withdrawn_versions);
    e["has_icon"] = json!(p.plugin.icon.is_some());
    e["has_icon_dark"] = json!(p.plugin.icon.is_some() && p.plugin.icon_dark.is_some());
    e
}

fn slug_of(name: &str) -> String {
    let mut s: String = name
        .to_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    while s.contains("--") {
        s = s.replace("--", "-");
    }
    let s: String = s.trim_matches('-').chars().take(24).collect();
    let s = s.trim_matches('-').to_string();
    if s.is_empty() {
        "source".into()
    } else {
        s
    }
}

/// An id for a new source: the one its index gives, unless a source here has
/// it, it is one of homeCore's own words, or a removed source with another
/// key had it; then the same with a number.
fn free_id(saved: &Saved, base: &str, fingerprint: &str) -> String {
    let base = if slug_ok(base) && !RESERVED_IDS.contains(&base) {
        base.to_string()
    } else {
        "source".to_string()
    };
    let taken = |id: &str| {
        saved.sources.iter().any(|s| s.id == id)
            || saved
                .removed
                .iter()
                .any(|r| r.id == id && !r.fingerprint.eq_ignore_ascii_case(fingerprint))
    };
    if !taken(&base) {
        return base;
    }
    (2..10_000)
        .map(|n| format!("{base}-{n}"))
        .find(|id| !taken(id))
        .unwrap_or_else(|| format!("{base}-{}", uuid::Uuid::new_v4().simple()))
}

/// Take a source out of the list, remembering whose key its id was.
fn forget(saved: &mut Saved, id: &str) {
    if let Some(rec) = saved.sources.iter().find(|s| s.id == id) {
        let fp = fingerprint(&rec.key).unwrap_or_default();
        saved.removed.retain(|r| r.id != id);
        saved.removed.push(Removed {
            id: id.to_string(),
            fingerprint: fp,
        });
    }
    saved.sources.retain(|s| s.id != id);
}

fn find_mut<'a>(saved: &'a mut Saved, id: &str) -> Result<&'a mut SourceRecord, Problem> {
    saved
        .sources
        .iter_mut()
        .find(|s| s.id == id)
        .ok_or_else(|| not_found(id))
}

fn not_found(id: &str) -> Problem {
    Problem::new(
        404,
        "no_such_source",
        format!("There is no source `{}` here.", clean(id, 64)),
        "Look at the list in Settings, Plugins, Sources",
    )
}

fn declared_problem(rec: &SourceRecord) -> Problem {
    Problem::new(
        409,
        "declared",
        format!(
            "{} is written in homecore.toml, so it is changed there.",
            rec.name
        ),
        "Edit the [[sources]] entry in homecore.toml and restart homeCore",
    )
}

fn hours_since(at: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(at)
        .ok()
        .map(|t| (chrono::Utc::now() - t.with_timezone(&chrono::Utc)).num_hours())
}

/// A source as the app is given it, with how it is doing.
fn view(rec: &SourceRecord, live: Option<&Live>) -> Value {
    let fp = fingerprint(&rec.key).unwrap_or_default();
    let index = live.and_then(|l| l.index.as_ref());
    let mut problem = live.and_then(|l| l.problem.clone());
    let mut status = match (&problem, rec.enabled, index) {
        (_, false, _) => "off",
        (Some(_), _, _) => "problem",
        (None, _, Some(_)) => "ok",
        (None, _, None) => "not_read",
    };
    if rec.enabled {
        // Nothing accepted for days, or a list that says it is old: said,
        // whatever else is.
        let quiet = index
            .and_then(|i| i.source.generated.as_deref())
            .and_then(hours_since)
            .filter(|h| *h > QUIET_AFTER_DAYS * 24);
        let unheard = hours_since(&rec.accepted_at).filter(|h| *h > STALE_AFTER_HOURS);
        if let Some(h) = unheard {
            status = "stale";
            let was = problem
                .as_ref()
                .map(|p| format!(" {}", p.message))
                .unwrap_or_default();
            problem = Some(Problem::new(
                502,
                "stale",
                format!(
                    "homeCore has had no list it accepts from {} for {} days.{was}",
                    rec.name,
                    h / 24
                ),
                "What is shown may be out of date, and a withdrawal would not be seen. Check \
                 the source's address, or ask whoever runs it",
            ));
        } else if let (Some(h), None) = (quiet, &problem) {
            status = "stale";
            problem = Some(Problem::new(
                502,
                "stale",
                format!("{}'s list was last made {} days ago.", rec.name, h / 24),
                "The source may no longer be kept up; what it lists may be out of date",
            ));
        }
    }
    json!({
        "id": rec.id,
        "name": rec.name,
        "kind": kind_of(&rec.url),
        "url": rec.url,
        "description": rec.description,
        "rules": rec.rules,
        "contact": rec.contact,
        "key_id": rec.key_id,
        "fingerprint": fp,
        "fingerprint_short": fingerprint_short(&fp),
        "enabled": rec.enabled,
        "declared": rec.declared,
        "removable": !rec.declared,
        "reviewed": false,
        "added_at": rec.added_at,
        "added_by": rec.added_by,
        "accepted_at": rec.accepted_at,
        "checked_at": live.map(|l| l.checked_at.clone()).unwrap_or_default(),
        "status": status,
        "problem": problem,
        "plugins": index.map(|i| i.plugins.len()),
        "left_out": index.map(|i| i.skipped.len()).unwrap_or(0),
        "new_key": live.and_then(|l| l.new_key.as_ref()).map(|k| {
            let fp = fingerprint(k).unwrap_or_default();
            json!({ "fingerprint_short": fingerprint_short(&fp), "fingerprint": fp })
        }),
    })
}

/// Put the sources' notices on the installed plugins they are about, and take
/// away the ones that no longer hold.
pub async fn apply_notices(s: &crate::AppState) {
    let (Some(sources), Some(mp)) = (&s.sources, &s.managed_plugins) else {
        return;
    };
    // Installed here by homeCore, and placed on a plugin runtime: a source's
    // word on a plugin holds wherever it runs.
    let mut held: Vec<Held> = mp
        .records()
        .into_iter()
        .map(|r| Held {
            package: r.package().to_string(),
            id: r.id,
            source: r.source,
            version: r.version,
        })
        .collect();
    match s.store.plugin_runtimes().all_placements() {
        Ok(placed) => held.extend(placed.into_iter().map(|p| Held {
            package: p.package().to_string(),
            id: p.plugin_id,
            source: p.source,
            version: p.version,
        })),
        Err(e) => tracing::warn!(
            error = %e,
            "Could not read which plugins are placed on plugin runtimes ({e}), so a source's \
             word on those (withdrawn, source removed) is not shown on them this time; it is \
             read again at the next check"
        ),
    }
    let mut notices = sources.plugin_notices(&held);
    let mut map = s.plugins.write().await;
    for (id, rec) in map.iter_mut() {
        rec.notices
            .retain(|n| n.code != WITHDRAWN && n.code != SOURCE_GONE);
        if let Some(mine) = notices.remove(id) {
            rec.notices.extend(mine);
        }
    }
}

/// Read every source now and then with nobody asking, and keep the notices
/// on installed plugins current. With no sources it reads nothing.
pub fn spawn_refresher(s: crate::AppState) {
    let Some(sources) = s.sources.clone() else {
        return;
    };
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(30)).await;
        loop {
            sources.refresh_due(REFRESH_EVERY).await;
            apply_notices(&s).await;
            tokio::time::sleep(Duration::from_secs(60)).await;
        }
    });
}

/// Read the sources that are due before the Catalog is shown.
pub async fn refresh_for_catalog(sources: &Sources) {
    sources.refresh_due(FRESH_FOR).await;
}

// ── The API ──────────────────────────────────────────────────────────────

use crate::audit;
use crate::auth_middleware::AuthUser;
use crate::AppState;
use axum::extract::{Path as UrlPath, State};
use axum::response::{IntoResponse, Response};
use axum::Json;

fn admin_only(user: &AuthUser) -> Option<Response> {
    (!user.is_admin()).then(|| {
        (
            StatusCode::FORBIDDEN,
            Json(json!({ "error": "admin role required" })),
        )
            .into_response()
    })
}

fn sources_of(s: &AppState) -> Result<Arc<Sources>, Box<Response>> {
    s.sources.clone().ok_or_else(|| {
        Box::new(
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({ "error": "plugin sources are not set up on this server" })),
            )
                .into_response(),
        )
    })
}

fn refused(p: &Problem) -> Response {
    (p.status(), Json(p.body())).into_response()
}

async fn audited(
    s: &AppState,
    user: &AuthUser,
    event: &str,
    target: &str,
    detail: Value,
    failed: Option<&Problem>,
) {
    let mut e = audit::entry_from_claims(&user.0, event).with_target("source", target);
    e.detail = detail;
    if let Some(p) = failed {
        e.result = hc_state::AuditResult::Error;
        e.detail["error"] = json!(p.message);
        e.detail["code"] = json!(p.code);
    }
    audit::emit(s, e).await;
}

/// homeCore's own registry, as the first source of the list.
fn official_view(s: &AppState) -> Value {
    json!({
        "id": OFFICIAL_ID,
        "name": "homeCore",
        "kind": "official",
        "description": "Built, signed and reviewed by homeCore. Always on.",
        "enabled": s.registry.is_some(),
        "declared": false,
        "removable": false,
        "reviewed": true,
        "status": if s.registry.is_some() { "ok" } else { "off" },
        "problem": null,
        "plugins": null,
    })
}

/// `GET /api/v1/sources`: homeCore's own registry, then every source added,
/// with how each is doing.
pub async fn list_sources(State(s): State<AppState>, user: AuthUser) -> Response {
    if let Some(no) = admin_only(&user) {
        return no;
    }
    let sources = match sources_of(&s) {
        Ok(x) => x,
        Err(r) => return *r,
    };
    let mut list = vec![official_view(&s)];
    list.extend(sources.list());
    let has_community = sources.list().iter().any(|v| v["kind"] == "community");
    let suggested = if has_community {
        json!([])
    } else {
        json!([{
            "name": "homeCore community plugins",
            "url": COMMUNITY_URL,
            "kind": "community",
            "description": "Plugins listed by their authors. Not reviewed by homeCore.",
        }])
    };
    Json(json!({ "sources": list, "suggested": suggested })).into_response()
}

#[derive(Deserialize)]
pub struct SourceAddress {
    #[serde(default)]
    pub url: String,
    /// The fingerprint the admin was shown and confirmed (to add).
    #[serde(default)]
    pub fingerprint: String,
}

/// `POST /api/v1/sources/preview`: read the source at an address and show
/// what it is and its key's fingerprint. Nothing is added.
pub async fn preview_source(
    State(s): State<AppState>,
    user: AuthUser,
    Json(body): Json<SourceAddress>,
) -> Response {
    if let Some(no) = admin_only(&user) {
        return no;
    }
    let sources = match sources_of(&s) {
        Ok(x) => x,
        Err(r) => return *r,
    };
    let got = sources.preview(&body.url).await;
    audited(
        &s,
        &user,
        "source.previewed",
        &clean(&body.url, 200),
        json!({ "fingerprint": got.as_ref().map(|p| p.fingerprint.clone()).unwrap_or_default() }),
        got.as_ref().err(),
    )
    .await;
    match got {
        Ok(p) => Json(json!(p)).into_response(),
        Err(p) => {
            tracing::warn!(
                url = %clean(&body.url, 200),
                "{} looked at a source to add and it was refused: {p}",
                user.0.sub
            );
            refused(&p)
        }
    }
}

/// `POST /api/v1/sources`: add the source at `url`, pinned to the key whose
/// `fingerprint` the admin confirmed.
pub async fn add_source(
    State(s): State<AppState>,
    user: AuthUser,
    Json(body): Json<SourceAddress>,
) -> Response {
    if let Some(no) = admin_only(&user) {
        return no;
    }
    let sources = match sources_of(&s) {
        Ok(x) => x,
        Err(r) => return *r,
    };
    if body.fingerprint.trim().is_empty() {
        let p = Problem::new(
            422,
            "key_not_confirmed",
            "A source is added with the fingerprint of its key, as confirmed by an admin.",
            "Ask for the source's preview first and send the fingerprint it shows",
        );
        return refused(&p);
    }
    let got = sources.add(&body.url, &body.fingerprint, &user.0.sub).await;
    audited(
        &s,
        &user,
        "source.added",
        got.as_ref()
            .ok()
            .and_then(|v| v["id"].as_str())
            .unwrap_or(&clean(&body.url, 200)),
        json!({ "url": clean(&body.url, 200), "fingerprint": clean(&body.fingerprint, 64) }),
        got.as_ref().err(),
    )
    .await;
    match got {
        Ok(v) => {
            apply_notices(&s).await;
            (StatusCode::CREATED, Json(v)).into_response()
        }
        Err(p) => {
            tracing::warn!(
                url = %clean(&body.url, 200),
                "{} tried to add a source and it was refused: {p}",
                user.0.sub
            );
            refused(&p)
        }
    }
}

#[derive(Deserialize)]
pub struct SourcePatch {
    #[serde(default)]
    pub enabled: Option<bool>,
    /// The fingerprint of the source's new key, confirmed by the admin.
    #[serde(default)]
    pub accept_key: Option<String>,
}

/// `PATCH /api/v1/sources/{id}`: turn a source on or off, or confirm the new
/// key it signs with.
pub async fn patch_source(
    State(s): State<AppState>,
    user: AuthUser,
    UrlPath(id): UrlPath<String>,
    Json(body): Json<SourcePatch>,
) -> Response {
    if let Some(no) = admin_only(&user) {
        return no;
    }
    let sources = match sources_of(&s) {
        Ok(x) => x,
        Err(r) => return *r,
    };
    if id == OFFICIAL_ID {
        return refused(&official_fixed());
    }
    if body.enabled.is_none() && body.accept_key.is_none() {
        return refused(&Problem::new(
            422,
            "nothing_to_change",
            "Nothing to change was sent.",
            "Send enabled, or accept_key with the new key's fingerprint",
        ));
    }
    let mut got = Err(not_found(&id));
    if let Some(fp) = &body.accept_key {
        got = sources.accept_key(&id, fp).await;
        audited(
            &s,
            &user,
            "source.key_confirmed",
            &id,
            json!({ "fingerprint": clean(fp, 64) }),
            got.as_ref().err(),
        )
        .await;
    }
    if let (Some(on), true) = (body.enabled, body.accept_key.is_none() || got.is_ok()) {
        got = sources.set_enabled(&id, on);
        audited(
            &s,
            &user,
            if on {
                "source.turned_on"
            } else {
                "source.turned_off"
            },
            &id,
            json!({}),
            got.as_ref().err(),
        )
        .await;
        if got.is_ok() {
            tracing::info!(
                source = %id,
                "{} turned the plugin source {id} {}",
                user.0.sub,
                if on {
                    "on; its plugins are listed in the Catalog again"
                } else {
                    "off; nothing from it is listed or installed, and what is installed keeps \
                     running without updates"
                }
            );
            if on {
                // The answer says how the read went.
                if let Err(p) = sources.refresh(&id, false).await {
                    tracing::debug!(source = %id, "Turned on, and its list could not be used: {p}");
                }
                got = sources.view_of(&id).ok_or_else(|| not_found(&id));
            }
        }
    }
    apply_notices(&s).await;
    match got {
        Ok(v) => Json(v).into_response(),
        Err(p) => {
            tracing::warn!(source = %id, "{} changed nothing on the source {id}: {p}", user.0.sub);
            refused(&p)
        }
    }
}

fn official_fixed() -> Problem {
    Problem::new(
        409,
        "official",
        "homeCore's own source is always there; it can't be removed, turned off or changed here.",
        "Nothing to do",
    )
}

/// `DELETE /api/v1/sources/{id}`: remove a source. What was installed from it
/// stays, and is named in the answer.
pub async fn delete_source(
    State(s): State<AppState>,
    user: AuthUser,
    UrlPath(id): UrlPath<String>,
) -> Response {
    if let Some(no) = admin_only(&user) {
        return no;
    }
    let sources = match sources_of(&s) {
        Ok(x) => x,
        Err(r) => return *r,
    };
    if id == OFFICIAL_ID {
        return refused(&official_fixed());
    }
    let got = sources.remove(&id);
    let kept: Vec<String> = s
        .managed_plugins
        .as_ref()
        .map(|mp| {
            mp.records()
                .into_iter()
                .filter(|r| source_id_of(&r.source) == Some(id.as_str()))
                .map(|r| r.id)
                .collect()
        })
        .unwrap_or_default();
    audited(
        &s,
        &user,
        "source.removed",
        &id,
        json!({ "plugins_kept": kept }),
        got.as_ref().err(),
    )
    .await;
    match got {
        Ok(rec) => {
            tracing::info!(
                source = %id,
                "{} removed the plugin source {} ({}). {} installed from it keep running and get \
                 no updates",
                user.0.sub,
                rec.name,
                rec.url,
                if kept.is_empty() {
                    "No plugins were installed from it; any".to_string()
                } else {
                    kept.join(", ")
                }
            );
            apply_notices(&s).await;
            Json(json!({ "removed": id, "plugins_kept": kept })).into_response()
        }
        Err(p) => {
            tracing::warn!(source = %id, "{} could not remove the source {id}: {p}", user.0.sub);
            refused(&p)
        }
    }
}

#[derive(Deserialize, Default)]
pub struct RefreshBody {
    /// Take the source's list as it is now, even where it went back: an
    /// admin's word that the source took something away on purpose.
    #[serde(default)]
    pub accept_changed: bool,
}

/// `POST /api/v1/sources/{id}/refresh`: read a source's list now.
pub async fn refresh_source(
    State(s): State<AppState>,
    user: AuthUser,
    UrlPath(id): UrlPath<String>,
    body: Option<Json<RefreshBody>>,
) -> Response {
    if let Some(no) = admin_only(&user) {
        return no;
    }
    let sources = match sources_of(&s) {
        Ok(x) => x,
        Err(r) => return *r,
    };
    let body = body.map(|b| b.0).unwrap_or_default();
    if id == OFFICIAL_ID {
        return Json(official_view(&s)).into_response();
    }
    let got = sources.refresh(&id, body.accept_changed).await;
    audited(
        &s,
        &user,
        "source.refreshed",
        &id,
        json!({ "accept_changed": body.accept_changed }),
        got.as_ref().err(),
    )
    .await;
    apply_notices(&s).await;
    match (got, sources.view_of(&id)) {
        // The source is there and says what is wrong with it.
        (_, Some(v)) => Json(v).into_response(),
        (Err(p), None) => refused(&p),
        (Ok(()), None) => refused(&not_found(&id)),
    }
}

#[cfg(test)]
#[path = "sources_tests.rs"]
mod tests;
