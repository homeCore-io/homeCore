//! Entries of homeCore's own config files that are left out when the file is
//! loaded — a mode in `modes.toml` or a helper in `glue.toml` with an id that
//! isn't `core.<kind>_<name>`, a helper of an unknown type, a file that
//! doesn't parse — are alerts, not only log lines: the mode or helper simply
//! isn't there, and nothing on a screen said why.
//!
//! Whoever loads a file reports what it left out with
//! [`crate::alerts::AlertsHandle::set_config_problems`], replacing what it
//! reported before; the alert engine raises one alert per entry
//! ([`alerts`]) and clears it once a load no longer leaves it out.

use std::collections::BTreeMap;
use std::path::Path;

use chrono::{DateTime, Utc};
use hc_types::alert::{Alert, AlertKind};
use hc_types::event::AlertSeverity;

/// One entry a config file's load left out, and what to do about it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigProblem {
    /// The file, as a person knows it: `modes.toml`, `glue.toml`.
    pub file: String,
    /// The entry, as the file names it (its `id`); empty for the file as a
    /// whole (it didn't parse).
    pub entry: String,
    /// What kind of entry: "mode", "helper".
    pub what: String,
    /// What is wrong: "its id is not a mode id".
    pub problem: String,
    /// What to do: "use core.mode_night".
    pub fix: String,
}

impl ConfigProblem {
    /// The problem in a sentence, for one about the file as a whole:
    /// "zigbee2mqtt.toml: its instance … . Give the profile another … ."
    pub fn sentence(&self) -> String {
        format!(
            "{}: {}. {}.",
            self.file,
            self.problem,
            capitalised(&self.fix)
        )
    }
}

/// What a file's entry of a kind should be: `core.mode_night` for
/// `mode_night` or `night`, when one can be made; `None` otherwise.
pub fn suggested_id(id: &str, kind_prefix: &str) -> Option<String> {
    let core = format!("{}.", crate::core_ids::CORE);
    let local = match id.strip_prefix(&core) {
        Some(l) => l,
        None if id.contains('.') => return None,
        None => id,
    };
    let local = hc_types::device_id::local_id(&[local])?;
    let local = if local.starts_with(kind_prefix) {
        local
    } else {
        format!("{kind_prefix}{local}")
    };
    let candidate = format!("{core}{local}");
    crate::core_ids::is_core_kind(&candidate, kind_prefix).then_some(candidate)
}

/// The fix for an entry whose id isn't one of `kind_prefix`'s: the id to
/// use, or the shape when none can be made from it.
pub fn id_fix(id: &str, kind_prefix: &str) -> String {
    match suggested_id(id, kind_prefix) {
        Some(s) => format!("use {s}"),
        None => format!("use an id like {}", crate::core_ids::expected(kind_prefix)),
    }
}

/// The modes `modes.toml` leaves out ([`crate::mode_manager::load_modes`]):
/// each whose id is not `core.mode_<name>`, or the whole file when it can't
/// be read. None when the file doesn't exist.
pub fn mode_problems(path: &Path) -> Vec<ConfigProblem> {
    use crate::mode_manager::MODE_PREFIX;
    let file = file_name(path, "modes.toml");
    match crate::mode_manager::read_modes_file(path) {
        Ok(modes) => modes
            .iter()
            .filter(|m| !crate::core_ids::is_core_kind(&m.id, MODE_PREFIX))
            .map(|m| ConfigProblem {
                file: file.clone(),
                entry: m.id.clone(),
                what: "mode".into(),
                problem: "its id is not a mode id".into(),
                fix: id_fix(&m.id, MODE_PREFIX),
            })
            .collect(),
        Err(e) => vec![unreadable(file, &e)],
    }
}

/// The problem for a file that couldn't be read or parsed at all.
pub fn unreadable(file: String, e: &anyhow::Error) -> ConfigProblem {
    ConfigProblem {
        file,
        entry: String::new(),
        what: String::new(),
        problem: format!("it could not be read, so nothing in it is loaded: {e:#}"),
        fix: "correct the file".into(),
    }
}

/// A profile in a plugin's instance.
///
/// A profile's devices are `<instance>.<local id>` and it relays every
/// command on `homecore/devices/<instance>/…`. In a plugin's instance (the
/// Zigbee2MQTT profile used `zigbee`, which is the Zigbee plugin's) each
/// command to the plugin's devices was sent a second time by the profile,
/// and the profile's devices were filed among the plugin's.
///
/// It is the error a profile is refused with when someone saves it or turns
/// it on from the app ([`crate::profiles::ProfileSet`]), and the alert for
/// one already in the folder ([`profile_instance_problems`]): one check
/// ([`profile_instance_clash`]) and one wording for both.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProfileInstanceClash {
    /// The instance the profile's devices would be in: `zigbee`.
    pub instance: String,
    /// The plugin that has it: `plugin.zigbee`.
    pub plugin: String,
}

impl ProfileInstanceClash {
    /// What is wrong, about "it" (the profile).
    pub fn problem(&self) -> String {
        format!(
            "its instance `{}` is also the plugin {}'s, so commands to that plugin's devices are sent twice and the profile's devices are mixed with the plugin's",
            self.instance, self.plugin
        )
    }

    /// What to do to a profile that is on.
    pub fn fix(&self) -> String {
        format!("{}, or turn the profile off", self.pick_another())
    }

    /// What to do, for a profile being refused.
    pub fn pick_another(&self) -> String {
        format!(
            "give the profile another `instance` (not `{}`)",
            self.instance
        )
    }
}

impl std::fmt::Display for ProfileInstanceClash {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}. {}",
            self.problem(),
            capitalised(&self.pick_another())
        )
    }
}

impl std::error::Error for ProfileInstanceClash {}

/// Whether a profile in `instance` would be in a plugin's: the clash with
/// the first of `plugin_ids` whose instance it is (`plugin.zigbee` for
/// `zigbee`), `None` when the instance is the profile's own.
pub fn profile_instance_clash<'a>(
    instance: &str,
    plugin_ids: impl IntoIterator<Item = &'a str>,
) -> Option<ProfileInstanceClash> {
    plugin_ids
        .into_iter()
        .find(|id| hc_types::device_id::instance_of(id) == instance)
        .map(|plugin| ProfileInstanceClash {
            instance: instance.to_string(),
            plugin: plugin.to_string(),
        })
}

/// The profiles whose instance is also a plugin's: one problem per file.
/// See [`ProfileInstanceClash`]. Nothing said so before.
pub fn profile_instance_problems<'a>(
    files: &[crate::profiles::ProfileFileStatus],
    plugin_ids: impl Iterator<Item = &'a str>,
) -> Vec<ConfigProblem> {
    let plugins: Vec<&str> = plugin_ids.collect();
    files
        .iter()
        .filter_map(|f| {
            let clash = profile_instance_clash(f.instance.as_deref()?, plugins.iter().copied())?;
            Some(ConfigProblem {
                file: f.file.clone(),
                entry: String::new(),
                what: "profile".into(),
                problem: clash.problem(),
                fix: clash.fix(),
            })
        })
        .collect()
}

/// `path`'s file name, else `fallback`.
pub fn file_name(path: &Path, fallback: &str) -> String {
    path.file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(fallback)
        .to_string()
}

/// One alert per problem, by file: a warning, kept from when it was first
/// raised.
pub fn alerts(
    problems: &BTreeMap<String, Vec<ConfigProblem>>,
    active: &BTreeMap<String, Alert>,
    now: DateTime<Utc>,
) -> BTreeMap<String, Alert> {
    let mut out = BTreeMap::new();
    for p in problems.values().flatten() {
        let id = format!("config:{}:{}", p.file, p.entry);
        let fix = capitalised(&p.fix);
        let (message, reason) = if p.entry.is_empty() {
            (p.sentence(), format!("{}. {fix}.", capitalised(&p.problem)))
        } else {
            (
                format!(
                    "{}: {} {:?} is left out: {}. {fix}.",
                    p.file, p.what, p.entry, p.problem
                ),
                format!("Left out of {}: {}. {fix}.", p.file, p.problem),
            )
        };
        out.insert(
            id.clone(),
            Alert {
                raised_at: active.get(&id).map_or(now, |a| a.raised_at),
                id,
                kind: AlertKind::Config,
                device_id: p.entry.clone(),
                rule_id: None,
                message,
                reason,
                severity: AlertSeverity::Warning,
                acknowledged: None,
                plugin_id: None,
                topic: None,
                key: Some(p.file.clone()),
                action: None,
                device_plugin_id: None,
                quiet: false,
            },
        );
    }
    out
}

fn capitalised(s: &str) -> String {
    let mut c = s.chars();
    match c.next() {
        Some(f) => f.to_uppercase().chain(c).collect(),
        None => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The Zigbee2MQTT profile's instance was `zigbee`, the Zigbee plugin's
    /// own. With both on, the profile relayed every command to the plugin's
    /// devices a second time, and nothing said the two were in each other's
    /// way.
    #[test]
    fn a_profile_in_a_plugin_s_instance_is_a_problem() {
        let file = |file: &str, instance: Option<&str>| crate::profiles::ProfileFileStatus {
            file: file.into(),
            name: instance.map(|_| "p".into()),
            description: None,
            instance: instance.map(Into::into),
            shipped: false,
            differs_from_shipped: false,
            error: None,
        };
        let files = [
            file("zigbee2mqtt.toml", Some("zigbee")),
            file("tasmota.toml", Some("tasmota")),
            file("broken.toml", None),
        ];
        let plugins = ["plugin.zigbee", "plugin.hue"];
        let out = profile_instance_problems(&files, plugins.iter().copied());
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].file, "zigbee2mqtt.toml");
        assert!(
            out[0].problem.contains("plugin.zigbee"),
            "{}",
            out[0].problem
        );
        // As an alert: about the file, and not "left out".
        let by_file = BTreeMap::from([(String::new(), out)]);
        let alerts = alerts(&by_file, &BTreeMap::new(), Utc::now());
        let a = &alerts["config:zigbee2mqtt.toml:"];
        assert!(a
            .message
            .starts_with("zigbee2mqtt.toml: its instance `zigbee`"));
        assert!(!a.message.contains("left out"));
        // The same check and wording refuse one from the app.
        let clash = profile_instance_clash("zigbee", plugins.iter().copied()).unwrap();
        assert_eq!(clash.plugin, "plugin.zigbee");
        assert!(a.message.contains(&clash.problem()), "{}", a.message);
        assert_eq!(
            clash.to_string(),
            "its instance `zigbee` is also the plugin plugin.zigbee's, so commands to that \
             plugin's devices are sent twice and the profile's devices are mixed with the \
             plugin's. Give the profile another `instance` (not `zigbee`)"
        );
        assert!(a.message.ends_with(
            "Give the profile another `instance` (not `zigbee`), or turn the profile off."
        ));
        assert_eq!(
            profile_instance_clash("zigbee2mqtt", plugins.iter().copied()),
            None
        );
        // Without the plugin, or in an instance of its own: nothing.
        assert!(profile_instance_problems(&files, ["plugin.hue"].into_iter()).is_empty());
        // The profile homeCore ships is in an instance of its own.
        let shipped = hc_topic_map::shipped::PROFILES
            .iter()
            .find(|(f, _)| *f == "zigbee2mqtt.toml")
            .unwrap()
            .1;
        let p = hc_topic_map::loader::load_profile_str(shipped).unwrap();
        assert_ne!(p.instance(), "zigbee");
    }

    #[test]
    fn a_fix_names_the_id_to_use() {
        assert_eq!(
            suggested_id("mode_night", "mode_").as_deref(),
            Some("core.mode_night")
        );
        assert_eq!(
            suggested_id("Night", "mode_").as_deref(),
            Some("core.mode_night")
        );
        assert_eq!(
            suggested_id("core.away", "mode_").as_deref(),
            Some("core.mode_away")
        );
        assert_eq!(suggested_id("hue.x", "mode_"), None);
        assert_eq!(id_fix("timer_tea", "timer_"), "use core.timer_tea");
        assert!(id_fix("hue.x", "mode_").starts_with("use an id like core.mode_"));
    }

    /// A bare mode id in modes.toml is an alert naming the file, the entry
    /// and the fix, until the file no longer has it.
    #[test]
    fn a_bare_mode_id_is_an_alert_until_fixed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("modes.toml");
        use crate::mode_manager::{
            ensure_default_modes, read_modes_file, write_modes, ModeConfig, ModeKind,
        };
        ensure_default_modes(&path).unwrap();
        let mut all = read_modes_file(&path).unwrap();
        let away = |id: &str| ModeConfig {
            id: id.into(),
            name: "Away".into(),
            kind: ModeKind::Manual,
            on_event: None,
            off_event: None,
            on_offset_minutes: 0,
            off_offset_minutes: 0,
        };
        all.push(away("mode_away"));
        write_modes(&path, &all).unwrap();
        let problems = mode_problems(&path);
        assert_eq!(problems.len(), 1, "{problems:?}");
        let now = Utc::now();
        let by_file = BTreeMap::from([("modes.toml".to_string(), problems)]);
        let out = alerts(&by_file, &BTreeMap::new(), now);
        let a = &out["config:modes.toml:mode_away"];
        assert_eq!(a.kind, AlertKind::Config);
        assert_eq!(a.severity, AlertSeverity::Warning);
        assert_eq!(
            a.message,
            "modes.toml: mode \"mode_away\" is left out: its id is not a mode id. \
             Use core.mode_away."
        );
        // Kept from when it was raised.
        let later = now + chrono::Duration::minutes(1);
        assert_eq!(alerts(&by_file, &out, later)[&a.id].raised_at, now);

        all.pop();
        all.push(away("core.mode_away"));
        write_modes(&path, &all).unwrap();
        assert!(mode_problems(&path).is_empty());

        std::fs::write(&path, "[[modes]\n").unwrap();
        let p = mode_problems(&path);
        assert_eq!(p.len(), 1);
        assert!(p[0].entry.is_empty());
        assert!(p[0].problem.starts_with("it could not be read"), "{p:?}");
    }
}
