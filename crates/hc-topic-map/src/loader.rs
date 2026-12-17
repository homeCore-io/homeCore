//! Profile directory loader.
//!
//! Reads all `*.toml` files from a directory and deserializes them into
//! `EcosystemProfile` values. Files that fail to parse are logged and skipped.
//! The `device-types.toml` file is handled separately by `DeviceTypeRegistry`.

use crate::profile::{EcosystemProfile, ProfileFile};
use anyhow::{Context, Result};
use tracing::{info, warn};

/// Files in the profiles folder that aren't profiles: the device type catalog,
/// and the logins devices use to reach the broker.
pub const NOT_PROFILES: &[&str] = &["device-types.toml", "logins.toml"];

/// Load a single profile from a TOML string: every profile is read through
/// here (the folder, the app's edits and previews).
///
/// Refused, with what to change: an instance that isn't one (`a-z 0-9 -`,
/// starting with a letter, not `core`), the `prefix` of before device ids
/// carried an instance, a `device_id` template with an instance in it, a
/// device table key that isn't a local id, and a command source outside the
/// profile's own branch (`homecore/devices/<instance>/…/cmd`), which would
/// never match.
pub fn load_profile_str(src: &str) -> Result<EcosystemProfile> {
    let file: ProfileFile = toml::from_str(src).context("Failed to parse ecosystem profile")?;
    let profile = file.ecosystem;
    check(&profile).with_context(|| format!("ecosystem profile {:?}", profile.name))?;
    Ok(profile)
}

fn check(p: &EcosystemProfile) -> Result<()> {
    use hc_types::device_id::{valid_instance, valid_local_id};
    let instance = p.instance();
    if !valid_instance(instance) || instance == "core" {
        anyhow::bail!(
            "instance {instance:?} is not an instance name (a-z 0-9 -, starting with a \
             letter, not core): set `instance` in [ecosystem]"
        );
    }
    if let Some(prefix) = &p.prefix {
        anyhow::bail!(
            "`prefix = {prefix:?}` is gone: devices are <instance>.<local id> \
             ({instance}.<local id> here). Remove `prefix`, write `device_id` templates as \
             local ids and command sources as homecore/devices/{instance}/…/cmd"
        );
    }
    for s in &p.state_topics {
        if let Some(t) = s.device_id.as_deref().filter(|t| t.contains('.')) {
            anyhow::bail!(
                "device_id {t:?} on {:?} is a local id: no instance in it (the device is \
                 {instance}.<local id>)",
                s.pattern
            );
        }
    }
    for id in p.devices.keys() {
        if !valid_local_id(id) {
            anyhow::bail!(
                "[ecosystem.devices.{id}] is keyed by local id (a-z 0-9 _ -): {instance}.<this>"
            );
        }
    }
    let branch = format!("homecore/devices/{instance}/");
    for c in &p.cmd_topics {
        let levels = c.source.split('/').count();
        if !c.source.starts_with(&branch) || !c.source.ends_with("/cmd") || levels != 5 {
            anyhow::bail!(
                "command source {:?} is not in the profile's branch: write it as \
                 {branch}<local id pattern>/cmd",
                c.source
            );
        }
    }
    Ok(())
}

/// Load all `*.toml` ecosystem profiles from `dir`.
/// `device-types.toml` is skipped (handled separately).
/// Files that cannot be parsed are logged and skipped without aborting.
pub fn load_profiles_from_dir(dir: &str) -> Result<Vec<EcosystemProfile>> {
    let entries =
        std::fs::read_dir(dir).with_context(|| format!("Cannot read profiles directory: {dir}"))?;

    let mut profiles = Vec::new();

    for entry in entries {
        let entry = match entry {
            Ok(e) => e,
            Err(e) => {
                warn!(
                    error = %e,
                    "Skipping an entry of the ecosystem profiles folder {dir} that could not be read: {e}. The other profiles still load"
                );
                continue;
            }
        };

        let path = entry.path();

        // Only process .toml files.
        if path.extension().and_then(|e| e.to_str()) != Some("toml") {
            continue;
        }

        let filename = path.file_name().and_then(|n| n.to_str()).unwrap_or("");

        // The catalog and the device logins live here too; they aren't profiles.
        if NOT_PROFILES.contains(&filename) {
            continue;
        }

        let text = match std::fs::read_to_string(&path) {
            Ok(t) => t,
            Err(e) => {
                warn!(
                    file = %path.display(),
                    error = %e,
                    "Could not read ecosystem profile {}: {e}. Its devices' topics are not translated; the other profiles still load",
                    path.display()
                );
                continue;
            }
        };

        match load_profile_str(&text) {
            Ok(profile) => {
                info!(
                    name = %profile.name,
                    file = %path.display(),
                    "Loaded ecosystem profile {} from {}",
                    profile.name,
                    path.display()
                );
                profiles.push(profile);
            }
            Err(e) => {
                warn!(
                    file = %path.display(),
                    error = %e,
                    "Ecosystem profile {} is not valid, so it was not loaded: {e:#}. Its devices' topics are not translated until the file is fixed",
                    path.display()
                );
            }
        }
    }

    Ok(profiles)
}

/// Read every `*.rhai` transform script in `dir`, as `(file name, source)`
/// sorted by file name, for [`crate::EcosystemRouter::with_scripts`].
///
/// Sorted so that when two scripts define the same function, which one wins
/// does not depend on the order the directory happens to list them in.
/// A missing directory has no scripts; an unreadable file is logged and skipped.
pub fn load_transforms_from_dir(dir: &str) -> Vec<(String, String)> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut paths: Vec<_> = entries
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.is_file() && p.extension().and_then(|e| e.to_str()) == Some("rhai"))
        .collect();
    paths.sort();
    paths
        .into_iter()
        .filter_map(|path| {
            let name = path.file_name()?.to_string_lossy().into_owned();
            match std::fs::read_to_string(&path) {
                Ok(src) => Some((name, src)),
                Err(e) => {
                    warn!(
                        file = %path.display(),
                        error = %e,
                        "Could not read the Rhai transform script {}: {e}. Its functions are not loaded, so profiles that use them do not translate those messages",
                        path.display()
                    );
                    None
                }
            }
        })
        .collect()
}

/// One profile file in a directory, read: its text, and the profile or why
/// it didn't load.
#[derive(Debug)]
pub struct ProfileRead {
    /// The file's name, e.g. `tasmota.toml`.
    pub file: String,
    pub text: String,
    /// The profile, or what is wrong with the file, said as TOML says it
    /// (with the line and column).
    pub result: std::result::Result<EcosystemProfile, String>,
}

/// Every `*.toml` profile file in `dir` except `device-types.toml`, sorted by
/// name, each with the profile or the reason it didn't load. Unlike
/// [`load_profiles_from_dir`], a file that doesn't parse is kept, with its
/// error, so the person can be shown what is wrong.
pub fn read_profiles_from_dir(dir: &str) -> Result<Vec<ProfileRead>> {
    let entries =
        std::fs::read_dir(dir).with_context(|| format!("Cannot read profiles directory: {dir}"))?;
    let mut paths: Vec<_> = entries
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.is_file() && p.extension().and_then(|e| e.to_str()) == Some("toml"))
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| !NOT_PROFILES.contains(&n))
        })
        .collect();
    paths.sort();
    Ok(paths
        .into_iter()
        .map(|path| {
            let file = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            match std::fs::read_to_string(&path) {
                Ok(text) => {
                    let result = toml::from_str::<ProfileFile>(&text)
                        .map(|f| f.ecosystem)
                        .map_err(|e| e.to_string());
                    ProfileRead { file, text, result }
                }
                Err(e) => ProfileRead {
                    file,
                    text: String::new(),
                    result: Err(format!("can't be read: {e}")),
                },
            }
        })
        .collect())
}

#[cfg(test)]
mod check_tests {
    use super::load_profile_str;

    fn err(src: &str) -> String {
        format!("{:#}", load_profile_str(src).unwrap_err())
    }

    /// A profile from before device ids carried an instance is refused, with
    /// what to change, not loaded to make devices nothing can command.
    #[test]
    fn a_profile_of_the_old_shape_is_refused_saying_what_to_change() {
        let old = "[ecosystem]\nname = \"plugs\"\nprefix = \"plug_\"\n";
        assert!(
            err(old).contains("`prefix = \"plug_\"` is gone"),
            "{}",
            err(old)
        );

        let flat = "[ecosystem]\nname = \"plugs\"\n[[ecosystem.cmd_topics]]\n\
                    source = \"homecore/devices/plug_{device}/cmd\"\ntarget = \"x/{device}\"\n";
        assert!(
            err(flat).contains("homecore/devices/plugs/<local id pattern>/cmd"),
            "{}",
            err(flat)
        );

        let dotted = "[ecosystem]\nname = \"plugs\"\n[[ecosystem.state_topics]]\n\
                      pattern = \"p/{device}\"\ndevice_id = \"plugs.{device}\"\n";
        assert!(err(dotted).contains("is a local id"), "{}", err(dotted));

        let key =
            "[ecosystem]\nname = \"plugs\"\n[ecosystem.devices.\"plugs.kettle\"]\nname = \"K\"\n";
        assert!(err(key).contains("keyed by local id"), "{}", err(key));

        for bad in ["Plugs", "core", "my_plugs"] {
            let src = format!("[ecosystem]\nname = \"{bad}\"\n");
            assert!(err(&src).contains("set `instance`"), "{bad}: {}", err(&src));
        }
    }

    #[test]
    fn the_instance_is_the_name_unless_given() {
        let p = load_profile_str("[ecosystem]\nname = \"plugs\"\n").unwrap();
        assert_eq!(p.instance(), "plugs");
        let p = load_profile_str(
            "[ecosystem]\nname = \"Zigbee2MQTT\"\ninstance = \"zigbee\"\n\
             [[ecosystem.cmd_topics]]\nsource = \"homecore/devices/zigbee/{device}/cmd\"\n",
        )
        .unwrap();
        assert_eq!(p.instance(), "zigbee");
    }
}
