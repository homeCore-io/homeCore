//! Device ids, the plugin instance that provides each, and their topics.
//!
//! A device is `<instance>.<local id>`: the instance is the plugin that
//! provides it, as core named it at install (`hue`, `hue-2`, `core`); the
//! local id is the plugin's own, unique within the instance. Its topics are
//! `homecore/devices/<instance>/<local id>/…`, so the broker can tell from
//! the topic alone which plugin a device belongs to and check it against the
//! login that sent it. See `claude-notes/plans/plugin_identity.md` §5.
//! Every device has an instance, core's own included (`core.mode_night`).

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

/// The topic for `kind` (one of [`DEVICE_TOPICS`]) of a device, in its
/// instance's branch: `hue.x` → `homecore/devices/hue/x/cmd`. `None` for an
/// id that isn't `<instance>.<local id>` ([`split`]): such a device has no
/// topics.
pub fn device_topic(device_id: &str, kind: &str) -> Option<String> {
    let (instance, local) = split(device_id)?;
    Some(format!("homecore/devices/{instance}/{local}/{kind}"))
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

/// A device topic read back: the device and what the topic is for, borrowed
/// from the topic.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeviceTopic<'a> {
    /// `hue` in `homecore/devices/hue/x/state`.
    pub instance: &'a str,
    /// `x` in `homecore/devices/hue/x/state`.
    pub local: &'a str,
    /// One of [`DEVICE_TOPICS`].
    pub kind: &'static str,
}

impl DeviceTopic<'_> {
    /// The device: `hue.x`.
    pub fn device_id(&self) -> String {
        format!("{}.{}", self.instance, self.local)
    }

    /// Whether this is the device `device_id`, without building its id.
    pub fn is(&self, device_id: &str) -> bool {
        split(device_id) == Some((self.instance, self.local))
    }
}

/// Read a device topic: `homecore/devices/<instance>/<local id>/<kind>`.
/// `None` for anything else, including filters (`+`, `#`) and an instance
/// or local id that is not valid.
///
/// What follows the device is one of [`DEVICE_TOPICS`]; the two-level ones
/// (`state/partial`, `cmd/result`) are matched first, and no one-level kind
/// is `partial` or `result`, so a local id that is also a kind's name
/// (`hue/state/state`) still reads right.
pub fn parse_device_topic(topic: &str) -> Option<DeviceTopic<'_>> {
    let rest = topic.strip_prefix("homecore/devices/")?;
    if rest.contains(['+', '#']) {
        return None;
    }
    let (middle, kind) = DEVICE_TOPICS.iter().find_map(|kind| {
        let middle = rest.strip_suffix(kind)?.strip_suffix('/')?;
        Some((middle, *kind))
    })?;
    let (instance, local) = middle.split_once('/')?;
    (valid_instance(instance) && valid_local_id(local)).then_some(DeviceTopic {
        instance,
        local,
        kind,
    })
}

/// The instance a device id says it belongs to, when it has one: `hue.x` →
/// `hue`. Such a device can only ever be its instance's.
pub fn owning_instance(device_id: &str) -> Option<&str> {
    split(device_id).map(|(instance, _)| instance)
}

/// The device a command topic is for, when it is one of core's own
/// (`homecore/devices/core/<local>/cmd`) whose local id starts with
/// `prefix`: how core's managers (`mode_…`, `timer_…`, `switch_…`) find
/// their commands. Another instance's device (`hue.switch_1`) is never
/// core's, whatever its local id.
pub fn cmd_for_prefix(topic: &str, prefix: &str) -> Option<String> {
    // The cheap test first: this runs for every message core hears.
    if !topic.ends_with("/cmd") || !topic.starts_with("homecore/devices/core/") {
        return None;
    }
    let t = parse_device_topic(topic)?;
    (t.kind == "cmd" && t.instance == "core" && t.local.starts_with(prefix)).then(|| t.device_id())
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
    fn a_device_topic_reads_back() {
        let t = |s| parse_device_topic(s).map(|d| (d.device_id(), d.kind));
        assert_eq!(
            t("homecore/devices/hue/x/state"),
            Some(("hue.x".into(), "state"))
        );
        assert_eq!(
            t("homecore/devices/hue/x/state/partial"),
            Some(("hue.x".into(), "state/partial"))
        );
        assert_eq!(
            t("homecore/devices/hue/x/cmd/result"),
            Some(("hue.x".into(), "cmd/result"))
        );
        // A local id that is also a kind's name.
        assert_eq!(
            t("homecore/devices/hue/state/state"),
            Some(("hue.state".into(), "state"))
        );
        assert_eq!(
            t("homecore/devices/hue/cmd/cmd/result"),
            Some(("hue.cmd".into(), "cmd/result"))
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
            // The flat shape from before instances is no device topic.
            "homecore/devices/hue_x/cmd",
            "homecore/devices/hue_x/state/partial",
            "homecore/devices/mode_night/state",
        ] {
            assert_eq!(t(bad), None, "{bad}");
        }
        let parsed = parse_device_topic("homecore/devices/hue/x/state").unwrap();
        assert!(parsed.is("hue.x"));
        assert!(!parsed.is("hue.y"));
        assert!(!parsed.is("hue_x"));
    }

    #[test]
    fn a_device_topic_is_built_only_for_an_id_with_an_instance() {
        assert_eq!(
            device_topic("hue.x", "cmd").as_deref(),
            Some("homecore/devices/hue/x/cmd")
        );
        assert_eq!(device_topic("hue_x", "cmd"), None);
        assert_eq!(device_topic("mode_night", "state"), None);
        for id in ["hue.x", "lutron.10", "core.mode_night"] {
            for kind in DEVICE_TOPICS {
                let topic = device_topic(id, kind).unwrap();
                let back = parse_device_topic(&topic).unwrap();
                assert_eq!((back.device_id().as_str(), back.kind), (id, kind));
            }
        }
        assert_eq!(owning_instance("hue-2.x"), Some("hue-2"));
        assert_eq!(owning_instance("hue_x"), None);
    }

    /// Core's own devices find their commands by prefix under the `core`
    /// instance; a plugin's device whose local id happens to start the same
    /// (`hue.switch_1`) is the plugin's, not core's.
    #[test]
    fn core_finds_only_its_own_commands_by_prefix() {
        assert_eq!(
            cmd_for_prefix("homecore/devices/core/switch_1/cmd", "switch_").as_deref(),
            Some("core.switch_1")
        );
        assert_eq!(
            cmd_for_prefix("homecore/devices/switch_1/cmd", "switch_"),
            None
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
        assert_eq!(
            cmd_for_prefix("homecore/devices/core/mode_1/cmd", "switch_"),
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
