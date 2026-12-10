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
/// `core.mode` → `core`; anything else as it is.
pub fn instance_of(plugin_id: &str) -> &str {
    if let Some(rest) = plugin_id.strip_prefix("plugin.") {
        rest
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
}
