//! Core's own devices — modes, timers and the other glue devices — are
//! `core.<local id>`, in core's own branch (`homecore/devices/core/…`), like
//! every plugin's are `<instance>.<local id>`. The local id starts with the
//! kind of device: `core.mode_night`, `core.timer_bathroom`,
//! `core.switch_auto_garage_door`.

use hc_types::device_id::split;

/// Core's instance: the first part of each of its devices' ids.
pub const CORE: &str = "core";

/// Whether `id` is one of core's devices of the kind whose local ids start
/// with `kind_prefix` (`mode_`, `timer_`, `switch_`…), with something after
/// the prefix: `core.mode_night` for `mode_`.
pub fn is_core_kind(id: &str, kind_prefix: &str) -> bool {
    split(id).is_some_and(|(instance, local)| {
        instance == CORE && local.len() > kind_prefix.len() && local.starts_with(kind_prefix)
    })
}

/// What an id of that kind looks like, for an error that says so:
/// `core.mode_<name>`.
pub fn expected(kind_prefix: &str) -> String {
    format!("{CORE}.{kind_prefix}<name> (a-z 0-9 _ -)")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_core_device_id_names_core_and_its_kind() {
        assert!(is_core_kind("core.mode_night", "mode_"));
        assert!(is_core_kind("core.timer_bathroom", "timer_"));
        assert!(!is_core_kind("mode_night", "mode_"), "no instance");
        assert!(
            !is_core_kind("core.mode_", "mode_"),
            "nothing after the kind"
        );
        assert!(!is_core_kind("core.timer_x", "mode_"), "another kind");
        assert!(!is_core_kind("hue.mode_x", "mode_"), "another instance");
        assert!(
            !is_core_kind("core.mode_Night", "mode_"),
            "not a valid local id"
        );
    }
}
