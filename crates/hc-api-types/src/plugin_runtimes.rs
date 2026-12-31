//! Wire types for plugin runtimes.
//!
//! A runtime is a container the operator runs, which hosts plugins written in
//! another language. The admin adds it in homeCore, which makes its login on
//! the spot and shows a [`ConnectionKey`] once. The operator pastes the key
//! into the runtime's page (or sets `HC_RUNTIME_KEY`), and the runtime connects
//! with it. Nothing asks to join and nothing waits for approval: adding it in
//! homeCore is the approval.
//!
//! Shared between core and `hc-runtime-host`, so the key is written and read by
//! the same code.

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// What a runtime can host: the language, the platform its artifacts must be
/// built for, and its architecture.
///
/// A runtime brings no interpreter of its own. Its `abi` is only the platform
/// tag its image satisfies (`manylinux_2_28` for Python, `glibc_2_28` for
/// Node); the interpreter comes from the registry, chosen per plugin by the
/// series in the plugin's own ABI tag (`cp313` of `cp313-manylinux_2_28`). See
/// `docs/pythonInterpretersPlan.md`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeCapabilities {
    /// e.g. `python`.
    pub kind: String,
    /// e.g. `manylinux_2_28`.
    pub abi: String,
    /// e.g. `x86_64`, `aarch64`.
    pub arch: String,
}

/// Whether `kind` can name a runtime kind: a lowercase name such as `python`,
/// `node`, `java` or `dotnet`. homeCore keeps no list of kinds. A kind is what
/// a runtime image says it hosts and what the registry publishes builds and
/// interpreters for.
pub fn valid_kind(kind: &str) -> bool {
    let mut chars = kind.chars();
    chars.next().is_some_and(|c| c.is_ascii_lowercase())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
}

/// The platform part of an ABI tag: `manylinux_2_28` of `cp313-manylinux_2_28`.
/// A tag with no interpreter series is all platform.
pub fn platform_of(abi: &str) -> &str {
    match series_of(abi) {
        Some(series) => abi[series.len()..].trim_start_matches('-'),
        None => abi,
    }
}

/// The interpreter series an ABI tag names: `cp313` of `cp313-manylinux_2_28`,
/// `node24` of `node24-glibc_2_28`. None for a bare platform tag.
///
/// A tag is `<series>-<platform>` or a bare `<platform>`, for every language:
/// platform tags never contain `-`, so the series is whatever comes before the
/// first one. What a series means is the registry's business, which lists the
/// interpreters for it; homeCore only matches the strings.
pub fn series_of(abi: &str) -> Option<&str> {
    let (head, platform) = abi.split_once('-')?;
    (!head.is_empty() && !platform.is_empty() && head.bytes().all(|b| b.is_ascii_alphanumeric()))
        .then_some(head)
}

/// The interpreter a placed plugin runs on, as core chose it from the signed
/// index. The runtime fetches it through core and checks the bytes against
/// `sha256`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InterpreterRef {
    /// e.g. `python`.
    pub kind: String,
    /// e.g. `3.13.18`.
    pub version: String,
    /// Hex sha256 of the interpreter archive.
    pub sha256: String,
}

/// Everything a runtime needs to connect, in one string an operator copies once.
///
/// `hcrt1.` and then the fields as base64url JSON. The secret is inside, so the
/// key is shown once and is as sensitive as a password.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConnectionKey {
    /// homeCore's address as the runtime reaches it, e.g. `http://homecore.local:8080`.
    pub url: String,
    /// The broker as the runtime reaches it.
    pub broker_host: String,
    pub broker_port: u16,
    pub runtime_id: String,
    /// The runtime's broker username, which is also the plugin id it registers as.
    pub username: String,
    /// The runtime's one password, for the broker and for homeCore's API.
    pub secret: String,
    /// What it was added to host. A runtime whose image is a different kind or
    /// ABI refuses the key.
    pub kind: String,
    pub abi: String,
}

const KEY_PREFIX: &str = "hcrt1.";

impl ConnectionKey {
    pub fn encode(&self) -> String {
        let json = serde_json::to_vec(self).expect("a key is plain strings and a port");
        format!("{KEY_PREFIX}{}", URL_SAFE_NO_PAD.encode(json))
    }

    /// Read a key as pasted. Spaces and line breaks a copy may have picked up
    /// are ignored.
    pub fn decode(text: &str) -> Result<Self, String> {
        let compact: String = text.chars().filter(|c| !c.is_whitespace()).collect();
        let body = compact.strip_prefix(KEY_PREFIX).ok_or_else(|| {
            "that isn't a runtime key: it should start with hcrt1. Copy it again from \
             homeCore, Settings, Plugins, Runtimes."
                .to_string()
        })?;
        let json = URL_SAFE_NO_PAD
            .decode(body)
            .map_err(|_| "the key is incomplete or damaged; copy it again".to_string())?;
        serde_json::from_slice(&json)
            .map_err(|_| "the key is incomplete or damaged; copy it again".to_string())
    }
}

/// `POST /plugin-runtimes`: add a runtime.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AddRuntimeRequest {
    pub name: String,
    /// The language it hosts, as its image names it: `python`, `node`, …
    /// ([`valid_kind`]). Its platform is learned when it first connects.
    pub kind: String,
    /// homeCore's address as the runtime will reach it. The app fills it in from
    /// the address it is using; the admin can change it.
    pub homecore_url: String,
    /// The most plugins it may hold, for the machine it runs on. None or 0: no limit.
    #[serde(default)]
    pub max_plugins: Option<u32>,
}

/// `PATCH /plugin-runtimes/{id}`: rename it or change its limit. A field left
/// out stays as it is; `max_plugins: null` (or 0) removes the limit.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UpdateRuntimeRequest {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default, with = "double_option")]
    pub max_plugins: Option<Option<u32>>,
}

/// Tells a field left out (`None`) from one set to null (`Some(None)`).
mod double_option {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    pub fn serialize<S: Serializer>(v: &Option<Option<u32>>, s: S) -> Result<S::Ok, S::Error> {
        v.serialize(s)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Option<u32>>, D::Error> {
        Option::<u32>::deserialize(d).map(Some)
    }
}

/// The answer to adding a runtime or resetting its login: the key, once, and
/// what is inside it for anyone setting a runtime up by hand.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IssuedKey {
    pub runtime: RuntimeSummary,
    pub key: String,
    pub details: ConnectionKey,
}

/// `POST /plugin-runtimes/{id}/hello`: what a runtime reports about itself when
/// it connects, and every so often after. Also how its page tests a key.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HelloRequest {
    pub capabilities: RuntimeCapabilities,
    pub host_version: String,
    pub hostname: String,
    pub network_mode: String,
    /// The port of the runtime's own page, inside its container. None: the page
    /// is off. Older runtimes don't send it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub page_port: Option<u16>,
    /// The page's address as the operator gave it (HC_RUNTIME_PAGE_URL), for
    /// when the address homeCore sees isn't one a browser can open.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub page_url: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HelloResponse {
    pub runtime_id: String,
    pub name: String,
    pub plugin_id: String,
    /// The oldest runtime host this homeCore works with. A runtime older than
    /// this says so on its own page.
    #[serde(default)]
    pub min_host_version: Option<String>,
}

/// A step of installing a plugin on a runtime, in the order they happen.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InstallStep {
    /// Fetching the interpreter the plugin runs on (Node, Python).
    Interpreter,
    /// Fetching a program the plugin starts beside itself (Zigbee2MQTT).
    Engine,
    /// Fetching the plugin's own package.
    Package,
    /// Unpacking it and making its environment.
    Setup,
    /// Starting it.
    Starting,
    /// Started: the install is over.
    Running,
    /// This try failed; `error` says why, and the runtime tries again.
    Failed,
}

impl InstallStep {
    pub fn word(self) -> &'static str {
        match self {
            InstallStep::Interpreter => "interpreter",
            InstallStep::Engine => "engine",
            InstallStep::Package => "package",
            InstallStep::Setup => "setup",
            InstallStep::Starting => "starting",
            InstallStep::Running => "running",
            InstallStep::Failed => "failed",
        }
    }
}

/// `POST /plugin-runtimes/{id}/progress`: where a runtime is with one plugin.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstallReport {
    pub plugin_id: String,
    pub step: InstallStep,
    /// What an interpreter or engine step fetches, e.g. `zigbee2mqtt`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// With `failed`: why.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// How one hosted plugin runs on its runtime, as the runtime itself says:
/// homeCore shows it on the plugin, and never guesses it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContainmentReport {
    pub plugin_id: String,
    /// Whether homeCore told the runtime to run it contained.
    pub contained: bool,
    /// What is in force for the run that last started. None when it is not
    /// contained, has not started, or could not be contained.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub in_force: Option<InForce>,
    /// Why it could not be contained, and so was not started.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refused: Option<String>,
}

/// What containment enforces for one run, on the runtime's kernel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct InForce {
    /// Files and folders are limited to the plugin's own.
    pub files: bool,
    /// Listening on TCP ports is limited to the ones it asks for.
    pub listening: bool,
}

/// Every hosted plugin's [`ContainmentReport`], sent whole each time: a
/// plugin not in it has nothing in force.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContainmentReports {
    #[serde(default)]
    pub plugins: Vec<ContainmentReport>,
}

/// What a plugin from a source may have beyond its own folder on its runtime,
/// as the source's signed index listed it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlacedAsks {
    #[serde(default)]
    pub listen: Vec<u16>,
    #[serde(default)]
    pub devices: Vec<String>,
}

/// Whether an entry point is one a package from a source may name: a module
/// (`hc_foo.main`) or a file in the package (`dist/index.js`), and never an
/// option, an absolute path or a way out of the package.
pub fn entrypoint_ok(entry: &str) -> bool {
    !entry.is_empty()
        && entry.len() <= 200
        && entry
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'/' | b'-'))
        && entry
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_alphanumeric() || b == b'_')
        && !entry.contains("..")
        && !entry.contains("//")
        && !entry.ends_with('/')
}

/// Whether a file a package carries is safe to unpack on a runtime: a link
/// in a package from a source must point inside the package. `path` is the
/// link's own place in the package and `target` what it points at.
pub fn link_stays_inside(path: &std::path::Path, target: &std::path::Path) -> bool {
    use std::path::Component;
    if target.is_absolute() {
        return false;
    }
    let mut depth: i64 = 0;
    let parent = path.parent().unwrap_or(std::path::Path::new(""));
    for c in parent.components().chain(target.components()) {
        match c {
            Component::Normal(_) => depth += 1,
            Component::CurDir => {}
            Component::ParentDir => {
                depth -= 1;
                if depth < 0 {
                    return false;
                }
            }
            Component::RootDir | Component::Prefix(_) => return false,
        }
    }
    true
}

/// A runtime as the admin list shows it. Never carries the secret.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RuntimeSummary {
    pub runtime_id: String,
    pub name: String,
    pub kind: String,
    pub abi: String,
    pub plugin_id: String,
    pub homecore_url: String,
    pub created_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_plugins: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hostname: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_ip: Option<String>,
    /// The runtime's own page: its port, and the address the operator set for
    /// it if any. A client builds the link from these and `source_ip`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub page_port: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub page_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_seen_at: Option<DateTime<Utc>>,
    /// True when the runtime's host is older than this homeCore expects. Updating
    /// it is pulling the newer image and restarting the container.
    #[serde(default)]
    pub outdated: bool,
    /// The oldest runtime host this homeCore works with.
    #[serde(default)]
    pub min_host_version: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key() -> ConnectionKey {
        ConnectionKey {
            url: "http://homecore.local:8080".into(),
            broker_host: "homecore.local".into(),
            broker_port: 1883,
            runtime_id: "rt-4f2a9c17".into(),
            username: "plugin.python-rt4f2a9c17".into(),
            secret: "hc_sk_abc".into(),
            kind: "python".into(),
            abi: "manylinux_2_28".into(),
        }
    }

    #[test]
    fn an_entry_point_is_a_module_or_a_file_in_the_package() {
        for ok in ["hc_foo.main", "index.js", "dist/main.mjs", "_x", "a-b/c.js"] {
            assert!(entrypoint_ok(ok), "{ok}");
        }
        for bad in [
            "",
            "-c",
            "--eval",
            "/bin/sh",
            "../x.js",
            "a/../../x.js",
            "a//b",
            "a/",
            "a b",
            "a;b",
            ".hidden",
            "x\ny",
        ] {
            assert!(!entrypoint_ok(bad), "{bad}");
        }
        assert!(!entrypoint_ok(&"a".repeat(201)));
    }

    #[test]
    fn a_link_in_a_package_points_inside_it() {
        use std::path::Path;
        let inside = [
            ("app/node_modules/.bin/tool", "../tool/cli.js"),
            ("app/a", "b"),
            ("app/x/y", "../../app/z"),
        ];
        for (at, to) in inside {
            assert!(
                link_stays_inside(Path::new(at), Path::new(to)),
                "{at} -> {to}"
            );
        }
        let outside = [
            ("app/a", "/etc/passwd"),
            ("a", "../b"),
            ("app/a", "../../etc"),
            ("app/x", "y/../../../z"),
        ];
        for (at, to) in outside {
            assert!(
                !link_stays_inside(Path::new(at), Path::new(to)),
                "{at} -> {to}"
            );
        }
    }

    #[test]
    fn a_key_round_trips() {
        let text = key().encode();
        assert!(text.starts_with("hcrt1."), "{text}");
        assert_eq!(ConnectionKey::decode(&text).unwrap(), key());
    }

    #[test]
    fn a_key_pasted_with_line_breaks_still_reads() {
        let text = key().encode();
        let (a, b) = text.split_at(20);
        assert_eq!(
            ConnectionKey::decode(&format!("  {a}\n{b} ")).unwrap(),
            key()
        );
    }

    #[test]
    fn something_else_pasted_says_what_it_should_be() {
        let err = ConnectionKey::decode("hc_sk_notakey").unwrap_err();
        assert!(err.contains("hcrt1."), "{err}");
        let err = ConnectionKey::decode("hcrt1.!!!").unwrap_err();
        assert!(err.contains("damaged"), "{err}");
    }

    #[test]
    fn any_lowercase_name_is_a_kind() {
        for k in ["python", "node", "java", "dotnet", "deno2"] {
            assert!(valid_kind(k), "{k}");
        }
        for k in ["", "Python", "2node", "node-js", "../x", "node js"] {
            assert!(!valid_kind(k), "{k}");
        }
    }

    #[test]
    fn an_abi_tag_splits_into_series_and_platform() {
        assert_eq!(series_of("cp313-manylinux_2_28"), Some("cp313"));
        assert_eq!(platform_of("cp313-manylinux_2_28"), "manylinux_2_28");
        assert_eq!(series_of("manylinux_2_28"), None);
        assert_eq!(platform_of("manylinux_2_28"), "manylinux_2_28");
        assert_eq!(series_of("node24-glibc_2_28"), Some("node24"));
        assert_eq!(platform_of("node24-glibc_2_28"), "glibc_2_28");
        assert_eq!(series_of("java21-glibc_2_28"), Some("java21"));
        assert_eq!(series_of("node22"), None);
        assert_eq!(series_of("-glibc_2_28"), None);
        assert_eq!(series_of("node24-"), None);
    }
}
