//! Device ids: `<instance>.<bridge>_<rid>`.
//!
//! One instance can serve several bridges, so every local id starts with its
//! bridge's id (`001788fffe6841b3`), and the bridge itself is just that. A
//! light, room, scene or sensor adds the Hue v2 resource id it was made from,
//! hyphens kept (`hue.001788fffe6841b3_019f9c7b-e17d-4bf0-86c6-30610690fd62`).
//! Resource ids are unique across kinds, so the kind isn't in the id; with
//! it, a sensor's id was over the 64-character limit.
//!
//! The instance is the process's: one plugin process is one instance, so it
//! is set once at startup ([`init`]) from the SDK's publisher, which builds
//! every id ([`plugin_sdk_rs::DevicePublisher::device_id`]).

use plugin_sdk_rs::{local_id, DevicePublisher};
use std::sync::OnceLock;
use tracing::error;

static PUBLISHER: OnceLock<DevicePublisher> = OnceLock::new();

/// Set this process's instance, before any id is made. An error for an
/// instance that can't carry device ids.
pub fn init(publisher: &DevicePublisher) -> anyhow::Result<()> {
    publisher.device_id("0")?;
    let _ = PUBLISHER.set(publisher.clone());
    Ok(())
}

fn publisher() -> Option<&'static DevicePublisher> {
    #[cfg(test)]
    return Some(PUBLISHER.get_or_init(|| DevicePublisher::test_instance("plugin.hue")));
    #[cfg(not(test))]
    PUBLISHER.get()
}

/// The local id of a bridge, or of one of its resources: `<bridge>` or
/// `<bridge>_<rid>`. `None` when the parts can't make one (over 64
/// characters, say).
pub fn local_of_parts(bridge_id: &str, rid: Option<&str>) -> Option<String> {
    match rid {
        None => local_id(&[bridge_id]),
        Some(rid) => local_id(&[bridge_id, rid]),
    }
}

/// [`device_id`] with the publisher given: for tests of another instance.
pub fn device_id_with(
    publisher: &DevicePublisher,
    bridge_id: &str,
    rid: Option<&str>,
) -> Option<String> {
    publisher.device_id(&local_of_parts(bridge_id, rid)?).ok()
}

/// The device id of a bridge (`rid` `None`) or one of its resources. Empty,
/// and said in the log, when no valid id can be made from them: a bridge id
/// in the settings too long or odd to be one, or [`init`] not called.
pub fn device_id(bridge_id: &str, rid: Option<&str>) -> String {
    match publisher().and_then(|p| device_id_with(p, bridge_id, rid)) {
        Some(id) => id,
        None => {
            error!(
                bridge_id,
                ?rid,
                "No valid homeCore device id can be made for Hue bridge {bridge_id}'s resource {} (the bridge id is too long or has characters an id cannot hold). It is left out; check the bridge id in the settings",
                rid.unwrap_or("(the bridge itself)")
            );
            String::new()
        }
    }
}

/// Whether a device id is one of this instance's: `hue.<local id>` for this
/// instance, whatever bridge.
pub fn is_own(device_id: &str) -> bool {
    publisher().is_some_and(|p| is_own_with(p, device_id))
}

fn is_own_with(publisher: &DevicePublisher, device_id: &str) -> bool {
    device_id
        .split_once('.')
        .and_then(|(_, local)| publisher.device_id(local).ok())
        .is_some_and(|id| id == device_id)
}

/// Bridges this plugin knows, by device id: a device belongs to the one
/// whose id is the longest that fits it.
static KNOWN_BRIDGES: std::sync::RwLock<Vec<String>> = std::sync::RwLock::new(Vec::new());

/// Note a bridge, so a device of another whose id starts with this one's
/// (`hue_lan` beside `hue`, ids made from an address) is not taken for its.
pub fn know_bridge(bridge_device_id: &str) {
    if bridge_device_id.is_empty() {
        return;
    }
    let mut known = KNOWN_BRIDGES.write().unwrap_or_else(|p| p.into_inner());
    if !known.iter().any(|b| b == bridge_device_id) {
        known.push(bridge_device_id.to_string());
    }
}

fn fits(device_id: &str, bridge_device_id: &str) -> bool {
    !bridge_device_id.is_empty()
        && device_id
            .strip_prefix(bridge_device_id)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('_'))
}

/// Whether a device id is a bridge's, or one of its resources' (the bridge
/// given by its own device id), and not a known bridge's with a longer id.
pub fn belongs_to_bridge(device_id: &str, bridge_device_id: &str) -> bool {
    fits(device_id, bridge_device_id)
        && !KNOWN_BRIDGES
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .any(|b| b.len() > bridge_device_id.len() && fits(device_id, b))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A bridge without an id gets one from its address; one at `hue` and
    /// one at `hue.lan` (`hue_lan`) must not take each other's devices.
    #[test]
    fn a_device_is_its_longest_matching_bridges() {
        know_bridge("hue.hue");
        know_bridge("hue.hue_lan");
        assert!(belongs_to_bridge("hue.hue_lan_l1", "hue.hue_lan"));
        assert!(!belongs_to_bridge("hue.hue_lan_l1", "hue.hue"));
        assert!(belongs_to_bridge("hue.hue_l1", "hue.hue"));
    }

    const BRIDGE: &str = "001788fffe6841b3";

    /// Real devices of the house's bridge, kind by kind.
    #[test]
    fn house_ids() {
        // The bridge (its API says the id in upper case).
        assert_eq!(device_id("001788FFFE6841B3", None), "hue.001788fffe6841b3");
        assert_eq!(device_id(BRIDGE, None), "hue.001788fffe6841b3");
        for (kind, rid, new) in [
            // Living Room Floor Lamp
            (
                "light",
                "019f9c7b-e17d-4bf0-86c6-30610690fd62",
                "hue.001788fffe6841b3_019f9c7b-e17d-4bf0-86c6-30610690fd62",
            ),
            // Office Motion
            (
                "motion",
                "f8574a7d-4263-497e-95bb-373a302154a2",
                "hue.001788fffe6841b3_f8574a7d-4263-497e-95bb-373a302154a2",
            ),
            // Tropical twilight
            (
                "scene",
                "01ca0aeb-6a64-418e-96e3-f79181ccb06c",
                "hue.001788fffe6841b3_01ca0aeb-6a64-418e-96e3-f79181ccb06c",
            ),
            // A room's grouped light (none published in the house; same shape).
            (
                "group",
                "f891081e-6c3a-4d0b-9f40-1a2b3c4d5e6f",
                "hue.001788fffe6841b3_f891081e-6c3a-4d0b-9f40-1a2b3c4d5e6f",
            ),
        ] {
            assert_eq!(device_id(BRIDGE, Some(rid)), new, "{kind}");
            assert!(new.len() - "hue.".len() <= 64);
            assert!(is_own(new));
            assert!(belongs_to_bridge(new, &device_id(BRIDGE, None)));
        }
    }

    /// Two bridges on one instance never share an id, and one bridge's id
    /// being the start of another's doesn't make their devices each other's.
    #[test]
    fn two_bridges_one_instance() {
        let a = "001788fffe68";
        let b = "001788fffe6841";
        let rid = "019f9c7b-e17d-4bf0-86c6-30610690fd62";
        assert_ne!(device_id(a, Some(rid)), device_id(b, Some(rid)));
        assert_ne!(device_id(a, None), device_id(b, None));
        let a_bridge = device_id(a, None);
        assert!(belongs_to_bridge(&a_bridge, &a_bridge));
        assert!(belongs_to_bridge(&device_id(a, Some(rid)), &a_bridge));
        assert!(!belongs_to_bridge(&device_id(b, Some(rid)), &a_bridge));
        assert!(!belongs_to_bridge(&device_id(b, None), &a_bridge));
        assert!(!belongs_to_bridge("anything", ""));
    }

    #[test]
    fn another_instance() {
        let second = DevicePublisher::test_instance("plugin.hue-2");
        assert_eq!(
            device_id_with(&second, BRIDGE, None).as_deref(),
            Some("hue-2.001788fffe6841b3")
        );
        let own = device_id(BRIDGE, None);
        assert!(!is_own_with(&second, &own));
        assert!(is_own_with(&second, "hue-2.001788fffe6841b3"));
        assert!(!is_own("hue-2.001788fffe6841b3"));
        assert!(!is_own("lutron.72"));
        assert!(!is_own("hue_001788fffe6841b3_light_03113f8a"));
        assert!(!is_own("hue.Not_Valid"));
    }

    #[test]
    fn ids_that_cannot_be_made_are_empty() {
        let long = "b".repeat(60);
        assert_eq!(
            device_id(&long, Some("019f9c7b-e17d-4bf0-86c6-30610690fd62")),
            ""
        );
        assert_eq!(device_id("", None), "");
    }
}
