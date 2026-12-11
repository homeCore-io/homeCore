//! Device ids, the plugin instance that provides each, and their topics.
//!
//! A device is `<instance>.<local id>`: the instance is the plugin that
//! provides it, as core named it at install (`hue`, `hue-2`, `core`); the
//! local id is the plugin's own, unique within the instance. Its topics are
//! `homecore/devices/<instance>/<local id>/…`, so the broker can tell from
//! the topic alone which plugin a device belongs to and check it against the
//! login that sent it. See `claude-notes/plans/plugin_identity.md` §5.
//!
//! Until the transition release ends, the flat topics
//! (`homecore/devices/<device id>/…`) are still accepted.

/// The longest instance name.
pub const INSTANCE_MAX: usize = 32;
/// The longest local id.
pub const LOCAL_ID_MAX: usize = 64;

/// The topics a plugin writes for one of its devices, after the device.
pub const DEVICE_WRITES: [&str; 6] = [
    "state",
    "state/partial",
    "availability",
    "schema",
    "alerts",
    "cmd/result",
];

/// The instance a plugin id names: `plugin.hue` → `hue`, `core.glue` and
/// `core.mode` → `core`; anything else as it is. A plugin is never `core`:
/// `plugin.core` names no instance (it stays as it is, which is none), so it
/// gets no branch and owns no device id.
pub fn instance_of(plugin_id: &str) -> &str {
    if let Some(rest) = plugin_id.strip_prefix("plugin.") {
        if rest == "core" {
            plugin_id
        } else {
            rest
        }
    } else if plugin_id == "core" || plugin_id.starts_with("core.") {
        "core"
    } else {
        plugin_id
    }
}

/// An instance name: `a-z 0-9 -`, starting with a letter, at most
/// [`INSTANCE_MAX`].
pub fn valid_instance(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= INSTANCE_MAX
        && name.starts_with(|c: char| c.is_ascii_lowercase())
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

/// A local id: `a-z 0-9 _ -`, starting with a letter or digit, at most
/// [`LOCAL_ID_MAX`]. Safe as one topic level, in a URL path, a file name and
/// a shell word as it is.
pub fn valid_local_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= LOCAL_ID_MAX
        && id.starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
        && id
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
}

/// A device id split at its first `.`: `(instance, local id)`, when both
/// parts are valid.
pub fn split(device_id: &str) -> Option<(&str, &str)> {
    let (instance, local) = device_id.split_once('.')?;
    (valid_instance(instance) && valid_local_id(local)).then_some((instance, local))
}

/// What a device topic is for, after the device: everything a plugin writes
/// ([`DEVICE_WRITES`]) and the command core sends.
pub const DEVICE_TOPICS: [&str; 7] = [
    "state/partial",
    "cmd/result",
    "state",
    "availability",
    "schema",
    "alerts",
    "cmd",
];

/// The topic for `kind` (one of [`DEVICE_TOPICS`]) of a device. A device id
/// with an instance (`hue.x`) is in its instance's branch
/// (`homecore/devices/hue/x/cmd`); an id from before instances is flat
/// (`homecore/devices/hue_x/cmd`).
pub fn device_topic(device_id: &str, kind: &str) -> String {
    match split(device_id) {
        Some((instance, local)) => format!("homecore/devices/{instance}/{local}/{kind}"),
        // TRANSITION(plugin-identity): flat topic for an id without an instance; remove with the flat topics.
        None => format!("homecore/devices/{device_id}/{kind}"),
    }
}

/// A local id built from parts (hub, kind, upstream id…), each made safe:
/// lower-cased, anything outside `a-z 0-9 _ -` turned into `_`, runs of `_`
/// collapsed and the ends trimmed; empty parts are skipped and the rest
/// joined with `_`. `None` when nothing is left or the result is longer
/// than [`LOCAL_ID_MAX`]: an id is never silently cut, which could make two
/// devices one.
///
/// Build it from the device's permanent upstream identity (serial, MAC,
/// hub-assigned number), never a display name; add the hub when one plugin
/// can serve more than one.
pub fn local_id(parts: &[&str]) -> Option<String> {
    let mut out = String::new();
    for part in parts {
        let mut clean = String::with_capacity(part.len());
        for c in part.chars().flat_map(char::to_lowercase) {
            let c = if c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' {
                c
            } else {
                '_'
            };
            if !(c == '_' && clean.ends_with('_')) {
                clean.push(c);
            }
        }
        let clean = clean.trim_matches(['_', '-']);
        if clean.is_empty() {
            continue;
        }
        if !out.is_empty() {
            out.push('_');
        }
        out.push_str(clean);
    }
    valid_local_id(&out).then_some(out)
}

/// The device id for a local id of this plugin's: `plugin.hue` and `abc` →
/// `hue.abc`. `None` when the local id isn't valid ([`valid_local_id`]).
pub fn device_id_for(plugin_id: &str, local: &str) -> Option<String> {
    let instance = instance_of(plugin_id);
    (valid_instance(instance) && valid_local_id(local)).then(|| format!("{instance}.{local}"))
}

/// A device topic read back: the device and what the topic is for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceTopic {
    /// `hue.x` from a branch topic; the id as written from a flat one.
    pub device_id: String,
    /// One of [`DEVICE_TOPICS`].
    pub kind: &'static str,
    /// Whether it came in the instance's branch.
    pub branch: bool,
}

impl DeviceTopic {
    /// The flat copy of a command [`command_topics`] also sends to a device
    /// with an instance. Core hears both; anything acting on a command acts
    /// on the branch one only.
    // TRANSITION(plugin-identity): goes when commands stop being doubled (command_topics).
    pub fn is_transition_copy(&self) -> bool {
        !self.branch && split(&self.device_id).is_some()
    }
}

/// Read a device topic of either shape. `None` for anything else, including
/// filters (`+`, `#`) and a branch whose instance or local id is not valid.
///
/// The shapes can't be confused: what follows the device is one of
/// [`DEVICE_TOPICS`], whose two-level ones (`state/partial`, `cmd/result`)
/// are matched first, and no one-level kind is `partial` or `result`.
pub fn parse_device_topic(topic: &str) -> Option<DeviceTopic> {
    let rest = topic.strip_prefix("homecore/devices/")?;
    if rest.contains(['+', '#']) {
        return None;
    }
    let (middle, kind) = DEVICE_TOPICS.iter().find_map(|kind| {
        let middle = rest.strip_suffix(kind)?.strip_suffix('/')?;
        Some((middle, *kind))
    })?;
    match middle.split_once('/') {
        // TRANSITION(plugin-identity): flat shape; remove with the flat topics (and `branch`).
        None if !middle.is_empty() => Some(DeviceTopic {
            device_id: middle.to_string(),
            kind,
            branch: false,
        }),
        None => None,
        Some((instance, local)) => {
            (valid_instance(instance) && valid_local_id(local)).then(|| DeviceTopic {
                device_id: format!("{instance}.{local}"),
                kind,
                branch: true,
            })
        }
    }
}

/// The instance a device id says it belongs to, when it has one: `hue.x` →
/// `hue`. Such a device can only ever be its instance's.
pub fn owning_instance(device_id: &str) -> Option<&str> {
    split(device_id).map(|(instance, _)| instance)
}

/// Where a command for a device goes. A device id with an instance gets it
/// in its branch and, until the transition release ends, on the flat topic
/// too: an id that only looks like one (`light.kitchen`, from before
/// instances) belongs to a plugin still listening there. The two shapes
/// can't both match one subscription, so no plugin hears it twice.
// TRANSITION(plugin-identity): the flat copy; becomes device_topic(id, "cmd") alone.
pub fn command_topics(device_id: &str) -> Vec<String> {
    let flat = format!("homecore/devices/{device_id}/cmd");
    match split(device_id) {
        Some(_) => vec![device_topic(device_id, "cmd"), flat],
        None => vec![flat],
    }
}

/// The device a command topic of either shape is for, when its local id
/// (the whole id, for one from before instances) starts with `prefix`:
/// how core's own devices (`mode_…`, `timer_…`, `switch_…`) find their
/// commands, before and after they move under the `core` instance. Another
/// instance's device (`hue.switch_1`) is never core's, whatever its local id.
pub fn cmd_for_prefix(topic: &str, prefix: &str) -> Option<String> {
    // TRANSITION(plugin-identity): drop the copy filter and the whole-id fallback below once core's devices are `core.…`.
    let t = parse_device_topic(topic).filter(|t| t.kind == "cmd" && !t.is_transition_copy())?;
    let local = match split(&t.device_id) {
        Some(("core", local)) => local,
        Some(_) => return None,
        None => t.device_id.as_str(),
    };
    local.starts_with(prefix).then_some(t.device_id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_plugin_id_names_its_instance() {
        assert_eq!(instance_of("plugin.hue"), "hue");
        assert_eq!(instance_of("plugin.hue-2"), "hue-2");
        assert_eq!(instance_of("core.glue"), "core");
        assert_eq!(instance_of("core.mode"), "core");
        assert_eq!(instance_of("hue"), "hue");
        // Core's branch is core's own.
        assert_eq!(instance_of("plugin.core"), "plugin.core");
        assert_eq!(device_id_for("plugin.core", "x"), None);
    }

    #[test]
    fn ids_are_safe_everywhere_as_they_are() {
        assert_eq!(split("hue.001788_light_a"), Some(("hue", "001788_light_a")));
        assert_eq!(split("lutron.10"), Some(("lutron", "10")));
        assert_eq!(split("hue-2.x"), Some(("hue-2", "x")));
        for bad in [
            "hue", "hue.", ".x", "Hue.x", "hue.X", "hue.a/b", "hue.a+b", "hue.a#", "hue.a b",
            "2hue.x", "hue._x",
        ] {
            assert_eq!(split(bad), None, "{bad}");
        }
        assert!(valid_local_id(&"a".repeat(LOCAL_ID_MAX)));
        assert!(!valid_local_id(&"a".repeat(LOCAL_ID_MAX + 1)));
    }

    #[test]
    fn a_device_topic_reads_back_in_either_shape() {
        let t = |s| parse_device_topic(s).map(|d| (d.device_id, d.kind, d.branch));
        assert_eq!(
            t("homecore/devices/hue/x/state"),
            Some(("hue.x".into(), "state", true))
        );
        assert_eq!(
            t("homecore/devices/hue/x/state/partial"),
            Some(("hue.x".into(), "state/partial", true))
        );
        assert_eq!(
            t("homecore/devices/hue/x/cmd/result"),
            Some(("hue.x".into(), "cmd/result", true))
        );
        assert_eq!(
            t("homecore/devices/hue_x/cmd"),
            Some(("hue_x".into(), "cmd", false))
        );
        assert_eq!(
            t("homecore/devices/hue_x/state/partial"),
            Some(("hue_x".into(), "state/partial", false))
        );
        assert_eq!(
            t("homecore/devices/hue_x/cmd/result"),
            Some(("hue_x".into(), "cmd/result", false))
        );
        // A local id that is also a kind's name.
        assert_eq!(
            t("homecore/devices/hue/state/state"),
            Some(("hue.state".into(), "state", true))
        );
        assert_eq!(
            t("homecore/devices/hue/cmd/cmd/result"),
            Some(("hue.cmd".into(), "cmd/result", true))
        );
        for bad in [
            "homecore/devices/state",
            "homecore/devices//state",
            "homecore/devices/+/state",
            "homecore/devices/hue/+/cmd",
            "homecore/devices/#",
            "homecore/devices/Hue/x/state",
            "homecore/devices/hue/X/state",
            "homecore/devices/a/b/c/state",
            "homecore/devices/hue_x/whatever",
            "homecore/plugins/hue/state",
        ] {
            assert_eq!(t(bad), None, "{bad}");
        }
    }

    #[test]
    fn a_device_topic_is_built_in_the_shape_its_id_has() {
        assert_eq!(device_topic("hue.x", "cmd"), "homecore/devices/hue/x/cmd");
        assert_eq!(device_topic("hue_x", "cmd"), "homecore/devices/hue_x/cmd");
        for id in ["hue.x", "lutron.10", "hue_x"] {
            for kind in DEVICE_TOPICS {
                let back = parse_device_topic(&device_topic(id, kind)).unwrap();
                assert_eq!((back.device_id.as_str(), back.kind), (id, kind));
            }
        }
        assert_eq!(owning_instance("hue-2.x"), Some("hue-2"));
        assert_eq!(owning_instance("hue_x"), None);
    }

    /// Core's own devices find their commands by prefix, flat or under the
    /// `core` instance; a plugin's device whose local id happens to start
    /// the same (`hue.switch_1`) is the plugin's, not core's.
    #[test]
    fn core_finds_only_its_own_commands_by_prefix() {
        assert_eq!(
            cmd_for_prefix("homecore/devices/switch_1/cmd", "switch_").as_deref(),
            Some("switch_1")
        );
        assert_eq!(
            cmd_for_prefix("homecore/devices/core/switch_1/cmd", "switch_").as_deref(),
            Some("core.switch_1")
        );
        assert_eq!(
            cmd_for_prefix("homecore/devices/hue/switch_1/cmd", "switch_"),
            None
        );
        assert_eq!(
            cmd_for_prefix("homecore/devices/zwave/timer_3/cmd", "timer_"),
            None
        );
        assert_eq!(
            cmd_for_prefix("homecore/devices/core/switch_1/state", "switch_"),
            None
        );
    }

    #[test]
    fn a_local_id_is_built_safe_from_parts() {
        assert_eq!(
            local_id(&["Bridge 1", "light", "00:17:88"]).as_deref(),
            Some("bridge_1_light_00_17_88")
        );
        assert_eq!(
            local_id(&["RINCON_000E58", ""]).as_deref(),
            Some("rincon_000e58")
        );
        assert_eq!(local_id(&["  --a//b--  "]).as_deref(), Some("a_b"));
        assert_eq!(local_id(&["Ünï"]).as_deref(), Some("n"));
        assert_eq!(local_id(&["", "  "]), None);
        assert_eq!(local_id(&[&"a".repeat(LOCAL_ID_MAX + 1)]), None);
        assert_eq!(
            device_id_for("plugin.hue", "abc").as_deref(),
            Some("hue.abc")
        );
        assert_eq!(
            device_id_for("plugin.hue-2", "x").as_deref(),
            Some("hue-2.x")
        );
        assert_eq!(device_id_for("plugin.hue", "A b"), None);
        assert_eq!(device_id_for("plugin.Hue", "a"), None);
    }
}
