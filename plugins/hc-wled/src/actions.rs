//! The plugin's own actions — on the plugin page, or asked by a client for
//! one controller (`device_id`, its homeCore id) — as opposed to the device
//! actions in `schema.rs`, which go to a device as commands.
//!
//! The three that only read — the catalogue, firmware status, sync peers —
//! are `read_only`, so any screen that shows a WLED may ask them (core's
//! `POST /plugins/{id}/query`); the rest need `plugins:write`.
//!
//! Each answers at once with what it found or did. Nothing here is a device
//! command: a firmware install from GitHub is (`install_firmware`), because it
//! is long and says how it goes as alerts; the two `firmware_file_*` actions
//! bracket an install whose file the app sends to the controller itself — an
//! image is megabytes, and MQTT here takes a quarter of one.

use std::time::Duration;

use plugin_sdk_rs::types::{Action, Capabilities, Concurrency, RequiresRole};
use serde_json::{json, Value};
use tracing::{info, warn};

use crate::config::{self, DeviceConfig};
use crate::runtime::Runtime;
use crate::wled::WledClient;
use crate::{bridge, catalog, controller, firmware, firmware_check};

#[allow(clippy::too_many_arguments)]
fn act(
    id: &str,
    label: &str,
    description: &str,
    params: Option<Value>,
    role: RequiresRole,
    timeout_ms: u64,
    danger: bool,
) -> Action {
    Action {
        id: id.into(),
        label: label.into(),
        description: Some(description.into()),
        params,
        result: None,
        stream: false,
        cancelable: false,
        concurrency: Concurrency::default(),
        item_key: None,
        item_operations: None,
        requires_role: role,
        timeout_ms: Some(timeout_ms),
        danger,
    }
}

fn device_param() -> Value {
    json!({ "device_id": { "type": "string", "description": "The controller's homeCore id (or its address). Optional when there is only one." } })
}

fn with_device(more: Value) -> Value {
    let mut p = device_param();
    if let (Some(a), Some(b)) = (p.as_object_mut(), more.as_object()) {
        for (k, v) in b {
            a.insert(k.clone(), v.clone());
        }
    }
    p
}

/// The capability manifest: every plugin action.
pub fn manifest() -> Capabilities {
    use RequiresRole::{Admin, ReadOnly, User};
    let mut actions = legacy();
    actions.extend([
        act("get_catalog", "Effect and palette catalogue",
            "Every effect with the controls it uses (sliders, options, colours, palette, by the names the controller gives them), and every palette with its colours — read from the controller now.",
            Some(device_param()), ReadOnly, 20_000, false),
        act("get_settings", "Controller settings",
            "The controller's own settings (cfg.json): LED outputs, buttons, timers, sync, clock, network. Secrets are hidden.",
            Some(device_param()), Admin, 15_000, false),
        act("apply_settings", "Change controller settings",
            "Merge `settings` into the controller's own settings. Some (LED outputs, network) take effect after a restart: `restart: true` does that.",
            Some(with_device(json!({
                "settings": { "type": "object", "description": "The part of cfg.json to change, in WLED's shape." },
                "restart": { "type": "boolean" }
            }))), Admin, 20_000, true),
        act("backup", "Back up a controller",
            "Its presets and settings (secrets hidden), returned and kept in the plugin's backups folder.",
            Some(device_param()), Admin, 30_000, false),
        act("list_backups", "Backups",
            "The backups kept for a controller — or every controller — newest first.",
            Some(device_param()), Admin, 15_000, false),
        act("get_backup", "One backup",
            "A kept backup, by its file name.",
            Some(with_device(json!({ "file": { "type": "string" } }))), Admin, 15_000, false),
        act("restore", "Restore a controller",
            "Put a backup back: its presets (replacing the controller's), its settings (merged, the controller's own secrets kept), or both. The backup is `backup` (a document) or `file` (a kept one).",
            Some(with_device(json!({
                "backup": { "type": "object" },
                "file": { "type": "string" },
                "presets": { "type": "boolean" },
                "settings": { "type": "boolean" }
            }))), Admin, 30_000, true),
        act("copy_presets", "Copy presets to another controller",
            "Replace one controller's presets with another's.",
            Some(json!({
                "from_device_id": { "type": "string" },
                "to_device_id": { "type": "string" }
            })), Admin, 30_000, true),
        act("copy_preset", "Copy one preset",
            "Put one preset on another controller — or the same one, as a duplicate. It keeps its number there when that is free, else takes the first free slot; `to_preset_id` chooses (and replaces what is there).",
            Some(json!({
                "from_device_id": { "type": "string" },
                "to_device_id": { "type": "string" },
                "preset_id": { "type": "integer" },
                "to_preset_id": { "type": "integer" }
            })), Admin, 30_000, true),
        act("firmware_status", "Firmware",
            "What each controller runs, its build and source, what is on offer for it, and any install under way or failed.",
            None, ReadOnly, 15_000, false),
        act("check_firmware", "Look for firmware now",
            "Ask GitHub now, rather than at the next daily check.",
            Some(device_param()), User, 30_000, false),
        act("firmware_file_begin", "Before installing a file",
            "Back up the controller and say an install is under way, before the app sends it a firmware file itself.",
            Some(with_device(json!({ "version": { "type": "string", "description": "What the file says it is, if known." } }))),
            Admin, 60_000, true),
        act("firmware_file_end", "After installing a file",
            "Wait for the controller to come back, and say what it runs — or, with `ok: false`, that sending the file failed.",
            Some(with_device(json!({
                "ok": { "type": "boolean" },
                "error": { "type": "string" },
                "version": { "type": "string" }
            }))), Admin, 200_000, false),
        act("install_firmware_file", "Install firmware from a file",
            "Install a firmware file sent with this action (`POST /plugins/plugin.wled/upload/install_firmware_file`): the controller is backed up first, sent the file, and waited for; it says what it runs then. `version`, if given, is what the file says it is, and checked afterwards.",
            Some(with_device(json!({ "version": { "type": "string" } }))),
            Admin, 240_000, true),
        act("add_device", "Add a controller",
            "Add the WLED at `host`. Its name and id come from the controller. The plugin restarts to take it on.",
            Some(json!({
                "host": { "type": "string" },
                "name": { "type": "string" },
                "area": { "type": "string" }
            })), Admin, 20_000, false),
        act("update_device", "Change a controller",
            "Move it to a new address, poll it at another rate, or keep its catalogue elsewhere. The plugin restarts to take it on.",
            Some(with_device(json!({
                "host": { "type": "string" },
                "poll_interval_secs": { "type": ["integer", "null"] },
                "catalog": { "type": ["string", "null"], "enum": ["controller", "app", null] }
            }))), Admin, 15_000, false),
        act("remove_device", "Remove a controller",
            "Stop looking after it. Its device leaves homeCore when the plugin restarts.",
            Some(device_param()), Admin, 15_000, true),
        act("nodes", "Sync peers",
            "The other WLEDs this one sees on WLED-Sync (`/json/nodes`).",
            Some(device_param()), ReadOnly, 15_000, false),
    ]);
    Capabilities {
        spec: "1".into(),
        plugin_id: String::new(),
        actions,
        api_scopes: Vec::new(),
    }
}

fn ok(v: Value) -> Option<Value> {
    let mut v = v;
    if let Some(o) = v.as_object_mut() {
        o.entry("status").or_insert(json!("ok"));
    }
    Some(v)
}

fn error(msg: impl std::fmt::Display) -> Option<Value> {
    Some(json!({ "status": "error", "error": msg.to_string() }))
}

/// Whether an action's params name a controller (`device_id` or `host`).
fn names_a_device(params: &Value) -> bool {
    ["device_id", "host"].iter().any(|k| {
        params
            .get(k)
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty())
    })
}

/// The controller an action names, or why not.
fn target<'a>(rt: &'a Runtime, params: &Value) -> Result<&'a DeviceConfig, Option<Value>> {
    rt.named(params).map_err(error)
}

/// A backup's file, by name, for a device: only a name, never a path.
fn backup_file(rt: &Runtime, dev: &DeviceConfig, name: &str) -> Result<std::path::PathBuf, String> {
    if name.is_empty() || name.contains('/') || name.contains('\\') || name.starts_with('.') {
        return Err(format!("`{name}` isn't a backup's name"));
    }
    Ok(rt
        .cfg
        .wled
        .backups_path(&rt.config_path)
        .join(&dev.local_id)
        .join(name))
}

/// A per-controller read's answer: ok when every controller answered, else an
/// error naming those that didn't (with what was read from the rest).
fn refreshed(devices: serde_json::Map<String, Value>, failed: Vec<String>) -> Option<Value> {
    if failed.is_empty() {
        return Some(json!({ "status": "ok", "devices": devices }));
    }
    Some(json!({
        "status": "error",
        "error": format!("couldn't read {}", failed.join(", ")),
        "devices": devices,
    }))
}

/// A kept backup: missing, unreadable and damaged each said as such.
fn read_backup(path: &std::path::Path, name: &str) -> Result<Value, String> {
    let bytes = std::fs::read(path).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            format!("no backup {name}")
        } else {
            format!("couldn't read the backup {name}: {e}")
        }
    })?;
    serde_json::from_slice(&bytes).map_err(|e| format!("the backup {name} is damaged: {e}"))
}

async fn catalogue(host: &str) -> anyhow::Result<Value> {
    let client = WledClient::new(host);
    let (names, meta, pal_names) = futures_util::join!(
        client.get_json("/json/effects"),
        client.get_json("/json/fxdata"),
        client.get_json("/json/palettes"),
    );
    let names = names?;
    // Without these (older firmware has neither) the catalogue still names
    // every effect and palette, only without their controls and colours.
    let meta = meta.unwrap_or_else(|e| {
        warn!(host, error = %e, "WLED at {host} gave no effect controls (/json/fxdata) for the effects catalogue: {e}. The catalogue names its effects without their controls (older firmware has none)");
        Value::Array(vec![])
    });
    let pal_names = pal_names?;
    // Palette colours come a page at a time; `m` says how many pages.
    let mut colours = serde_json::Map::new();
    let mut page = 0;
    loop {
        let p = match client.get_json(&format!("/json/palx?page={page}")).await {
            Ok(p) => p,
            Err(e) => {
                warn!(host, page, error = %e, "WLED at {host} did not give page {page} of its palette colours (/json/palx): {e}. The catalogue has the colours read so far; the rest of the palettes show without colours");
                break;
            }
        };
        if let Some(o) = p.get("p").and_then(Value::as_object) {
            colours.extend(o.clone());
        }
        let last = p.get("m").and_then(Value::as_u64).unwrap_or(0);
        if page >= last || page > 40 {
            break;
        }
        page += 1;
    }
    let effects = catalog::effects(
        names.as_array().map(Vec::as_slice).unwrap_or_default(),
        meta.as_array().map(Vec::as_slice).unwrap_or_default(),
    );
    let palettes: Vec<Value> = pal_names
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default()
        .iter()
        .enumerate()
        .filter_map(|(id, n)| {
            let name = n.as_str()?;
            Some(catalog::palette(
                id as i64,
                name,
                colours.get(&id.to_string()),
            ))
        })
        .collect();
    let (ver, _, _) = firmware::identify(host).await.unwrap_or_else(|e| {
        warn!(host, error = %e, "Could not read the firmware version of WLED at {host} for its effects catalogue: {e}. The catalogue is kept without a firmware version");
        Default::default()
    });
    Ok(json!({
        "firmware": ver,
        "fetched_at": chrono::Utc::now().to_rfc3339(),
        "effects": effects,
        "palettes": palettes,
    }))
}

/// Run a plugin action. `None` for one this plugin doesn't have.
pub async fn run(rt: &Runtime, action: &str, params: &Value) -> Option<Value> {
    match action {
        // **Say everything again.**
        //
        // Registration and schema publication happen once, in the startup
        // loop. Core can lose a schema while this plugin is still running —
        // an unregister deletes the device *and* its schema, and a restore
        // from an older backup predates it — and until this action existed
        // the only repair was restarting the plugin.
        //
        // Everything here is an upsert against a retained topic, so running
        // it when nothing is wrong costs one publish per device and changes
        // nothing.
        "republish_devices" => {
            let mut republished = 0usize;
            let mut failed: Vec<String> = Vec::new();
            for dev in &rt.cfg.devices {
                if let Err(e) = rt
                    .publisher
                    .register_device_full(
                        &dev.device_id,
                        &dev.name,
                        Some("light"),
                        dev.area.as_deref(),
                        Some(crate::schema::capabilities()),
                    )
                    .await
                {
                    warn!(hc_id = %dev.device_id, error = %e, "Republish devices: could not register WLED {} ({}) with homeCore again: {e}. Skipped; its schema is not sent either, and the action reports it as failed", dev.name, dev.device_id);
                    failed.push(dev.device_id.clone());
                    continue;
                }
                if let Err(e) = rt
                    .publisher
                    .register_device_schema_json(&dev.device_id, &rt.schema_for(&dev.device_id))
                    .await
                {
                    warn!(hc_id = %dev.device_id, error = %e, "Republish devices: could not send WLED {} ({})'s control schema to homeCore again: {e}. The action reports it as failed; run it again", dev.name, dev.device_id);
                    failed.push(dev.device_id.clone());
                    continue;
                }
                rt.wake(&dev.device_id);
                republished += 1;
            }
            info!(republished, failed = failed.len(), "Republish devices: sent the registration and schema of {republished} WLED controller(s) to homeCore again; {} failed", failed.len());
            if failed.is_empty() {
                Some(json!({ "status": "ok", "republished": republished }))
            } else {
                Some(json!({
                    "status": "error",
                    "error": format!("couldn't republish {}", failed.join(", ")),
                    "republished": republished,
                    "failed": failed,
                }))
            }
        }
        "discover_devices" => {
            // PRIMARY: mDNS browse for `_wled._tcp.local.` — finds every WLED
            // on the local subnet with zero configuration. This is what makes
            // "discover" actually discover; the mesh-peer probe below only ever
            // learns about hosts adjacent to one you already know.
            let (mdns_nodes, mut probe_errors) =
                crate::discovery::mdns_discover(Duration::from_secs(4)).await;
            let mdns_count = mdns_nodes.len();

            // SEEDS for WLED-Sync mesh-peer enrichment: everything mDNS just
            // found, plus configured device hosts, plus any explicit
            // `[wled].discovery_hosts`. The last is an OPTIONAL fallback for
            // WLEDs on other subnets, since mDNS is link-local and doesn't
            // route across VLANs — not a requirement for local discovery.
            let mut seeds: Vec<String> = Vec::new();
            for n in &mdns_nodes {
                if let Some(ip) = n.get("ip").and_then(|v| v.as_str()) {
                    if !ip.is_empty() {
                        seeds.push(ip.to_string());
                    }
                }
            }
            for d in &rt.cfg.devices {
                if !seeds.iter().any(|s| s == &d.host) {
                    seeds.push(d.host.clone());
                }
            }
            for h in &rt.cfg.wled.discovery_hosts {
                if !seeds.iter().any(|s| s == h) {
                    seeds.push(h.clone());
                }
            }

            // Query every seed CONCURRENTLY; merge + dedup peer lists. Serial
            // probing here (5s/host) used to blow past core's response window
            // and 504 the whole discovery on one unreachable host.
            let results = futures_util::future::join_all(seeds.iter().map(|seed| {
                let seed = seed.clone();
                async move {
                    let nodes = WledClient::new(&seed).get_nodes().await;
                    (seed, nodes)
                }
            }))
            .await;

            // Merge mDNS hits first (they carry `source:"mdns"`), then the
            // mesh-peer lists, deduping by resolved IP.
            let mut merged: Vec<serde_json::Value> = Vec::new();
            let mut seen_ips: std::collections::HashSet<String> = Default::default();
            for node in mdns_nodes {
                let ip = node
                    .get("ip")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_string();
                if ip.is_empty() || seen_ips.insert(ip) {
                    merged.push(node);
                }
            }
            for (seed, nodes_res) in results {
                match nodes_res {
                    Ok(nodes) => {
                        let arr = match nodes.get("nodes").and_then(|v| v.as_array()) {
                            Some(a) => a.clone(),
                            None => nodes.as_array().cloned().unwrap_or_default(),
                        };
                        for node in arr {
                            let ip = node.get("ip").and_then(|v| v.as_str()).map(str::to_string);
                            let dedup_key = ip.clone().unwrap_or_default();
                            if dedup_key.is_empty() || seen_ips.insert(dedup_key) {
                                merged.push(node);
                            }
                        }
                    }
                    Err(e) => {
                        probe_errors.push(json!({
                            "host": seed,
                            "error": e.to_string(),
                        }));
                    }
                }
            }

            let count = merged.len();
            Some(json!({
                "status": "ok",
                "discovered": merged,
                "count": count,
                "mdns_count": mdns_count,
                "seeds": seeds,
                "errors": probe_errors,
                "message": format!(
                    "Discovered {count} WLED device(s) — {mdns_count} via mDNS."
                ),
            }))
        }
        "refresh_effects_palettes" => {
            // Per device, concurrently. Serially this was two 5s calls each,
            // so a single unreachable WLED already blew past core's 5s default
            // response window and 504'd the whole action — the same failure
            // `discover_devices` was fixed for, left in place here.
            let results =
                futures_util::future::join_all(rt.cfg.devices.iter().map(|d| async move {
                    let client = WledClient::new(&d.host);
                    let (effects, palettes) =
                        futures_util::join!(client.get_effect_names(), client.get_palette_names());
                    (d, effects, palettes)
                }))
                .await;

            let mut per_device = serde_json::Map::new();
            let mut failed = Vec::new();
            for (d, effects, palettes) in results {
                let mut why = Vec::new();
                for (what, e) in [
                    ("effects", effects.as_ref().err()),
                    ("palettes", palettes.as_ref().err()),
                ] {
                    if let Some(e) = e {
                        warn!(hc_id = %d.device_id, host = %d.host, error = %e, "Refresh effects and palettes: could not read the {what} of WLED {} at {}: {e}. Its {what} are left out of the answer, which reports it as failed", d.name, d.host);
                        why.push(format!("{what}: {e}"));
                    }
                }
                if !why.is_empty() {
                    failed.push(format!("{} ({})", d.device_id, why.join("; ")));
                }
                per_device.insert(
                    d.device_id.clone(),
                    json!({
                        "host": d.host,
                        "effects": effects.ok(),
                        "palettes": palettes.ok(),
                        "errors": why,
                    }),
                );
            }
            refreshed(per_device, failed)
        }
        "refresh_presets" => {
            let results =
                futures_util::future::join_all(rt.cfg.devices.iter().map(|d| async move {
                    let client = WledClient::new(&d.host);
                    (d, client.get_presets().await)
                }))
                .await;

            let mut per_device = serde_json::Map::new();
            let mut failed = Vec::new();
            for (d, presets) in results {
                let error = presets.as_ref().err().map(|e| {
                    warn!(hc_id = %d.device_id, host = %d.host, error = %e, "Refresh presets: could not read the presets of WLED {} at {}: {e}. The answer reports it as failed", d.name, d.host);
                    failed.push(format!("{} ({e})", d.device_id));
                    e.to_string()
                });
                per_device.insert(
                    d.device_id.clone(),
                    json!({
                        "host": d.host,
                        "presets": presets.ok(),
                        "error": error,
                    }),
                );
            }
            refreshed(per_device, failed)
        }
        "reboot" => {
            // `host` narrows it to one device, named by its address or its
            // homeCore id. It used to be ignored — the closure never saw the
            // params — so asking for one strip rebooted every one.
            let chosen = match reboot_targets(params, &rt.cfg.devices) {
                Ok(c) => c,
                Err(e) => return Some(json!({ "status": "error", "error": e })),
            };
            let outcomes = futures_util::future::join_all(chosen.into_iter().map(|d| async move {
                rt.expect_restart(&d.device_id);
                let client = WledClient::new(&d.host);
                (d, client.reboot().await)
            }))
            .await;

            let mut rebooted = Vec::new();
            let mut failed = Vec::new();
            for (d, outcome) in outcomes {
                match outcome.map_err(|e| (reboot_refused(&e), e)) {
                    Ok(()) => rebooted.push(d.host.clone()),
                    Err((false, e)) => {
                        // Sent, but no answer: most likely it went down
                        // before answering, as a reboot does.
                        info!(host = %d.host, error = %e, "WLED {} at {} gave no answer to the reboot request ({e}); taken as rebooting, since a controller often goes down before it answers", d.name, d.host);
                        rebooted.push(d.host.clone());
                    }
                    Err((true, e)) => {
                        warn!(host = %d.host, error = %e, "WLED {} at {} refused the reboot request: {e}. It was not rebooted; the action reports it as failed", d.name, d.host);
                        failed.push(json!({ "host": d.host, "error": e.to_string() }));
                    }
                }
            }
            if failed.is_empty() {
                Some(json!({ "status": "ok", "rebooted": rebooted }))
            } else {
                let hosts: Vec<&str> = failed.iter().filter_map(|f| f["host"].as_str()).collect();
                Some(json!({
                    "status": "error",
                    "error": format!("couldn't reboot {}", hosts.join(", ")),
                    "rebooted": rebooted,
                    "failed": failed,
                }))
            }
        }
        "get_catalog" => {
            let dev = match target(rt, params) {
                Ok(d) => d,
                Err(e) => return e,
            };
            match catalogue(&dev.host).await {
                Ok(c) => ok(c),
                Err(e) => error(format!("the controller isn't answering: {e}")),
            }
        }
        "get_settings" => {
            let dev = match target(rt, params) {
                Ok(d) => d,
                Err(e) => return e,
            };
            match controller::settings(&dev.host).await {
                Ok(s) => ok(json!({ "sections": controller::sections(&s), "settings": s })),
                Err(e) => error(e),
            }
        }
        "apply_settings" => {
            let dev = match target(rt, params) {
                Ok(d) => d,
                Err(e) => return e,
            };
            let Some(patch) = params.get("settings").filter(|s| s.is_object()) else {
                return error("`settings` to change");
            };
            if let Err(e) = controller::apply_settings(&dev.host, patch).await {
                return error(e);
            }
            let restart = params.get("restart").and_then(Value::as_bool) == Some(true);
            if restart {
                rt.expect_restart(&dev.device_id);
                if let Err(e) = WledClient::new(&dev.host).reboot().await {
                    if reboot_refused(&e) {
                        warn!(host = %dev.host, error = %e, "WLED {} at {}: the settings were saved, but it refused the restart that applies them: {e}. Restart the controller to take them", dev.name, dev.host);
                        rt.wake(&dev.device_id);
                        return error(format!(
                            "the settings are saved, but the controller didn't restart to take them: {e}"
                        ));
                    }
                    info!(host = %dev.host, error = %e, "WLED {} at {} gave no answer to the restart after saving its settings ({e}); taken as restarting, since a controller often goes down before it answers", dev.name, dev.host);
                }
            }
            rt.wake(&dev.device_id);
            ok(json!({ "restarted": restart }))
        }
        "backup" => {
            let dev = match target(rt, params) {
                Ok(d) => d,
                Err(e) => return e,
            };
            let backup = match controller::backup(&dev.host).await {
                Ok(b) => b,
                Err(e) => return error(e),
            };
            // Taken (and answered); keeping a copy with the plugin may still
            // fail, which the answer says.
            match bridge::save_backup(rt, dev, "on-request").await {
                Ok(file) => ok(json!({ "backup": backup, "file": file })),
                Err(e) => {
                    warn!(hc_id = %dev.device_id, error = %e, "Backup of WLED {} ({}) was read but could not be saved in the plugin's backups folder: {e}. The backup is still returned to the caller; check that the folder is writable", dev.name, dev.device_id);
                    ok(json!({ "backup": backup, "file": null, "not_kept": e.to_string() }))
                }
            }
        }
        "list_backups" => {
            let root = rt.cfg.wled.backups_path(&rt.config_path);
            // One controller when one is named, and it must be one: an
            // unknown id used to list every controller's backups instead.
            let only = if names_a_device(params) {
                match target(rt, params) {
                    Ok(d) => Some(d.device_id.clone()),
                    Err(e) => return e,
                }
            } else {
                None
            };
            let mut out = Vec::new();
            for dev in &rt.cfg.devices {
                if only.as_ref().is_some_and(|o| o != &dev.device_id) {
                    continue;
                }
                let dir = root.join(&dev.local_id);
                let rd = match std::fs::read_dir(&dir) {
                    Ok(rd) => rd,
                    // None kept for it yet.
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(e) => {
                        return error(format!(
                            "couldn't read the backups of {} ({}): {e}",
                            dev.device_id,
                            dir.display()
                        ))
                    }
                };
                for e in rd {
                    let e = match e {
                        Ok(e) => e,
                        Err(e) => return error(format!("couldn't read {}: {e}", dir.display())),
                    };
                    let name = e.file_name().to_string_lossy().to_string();
                    if !name.ends_with(".json") {
                        continue;
                    }
                    let size = match e.metadata() {
                        Ok(m) => m.len(),
                        Err(err) => {
                            warn!(file = %e.path().display(), error = %err, "Could not read the size of the backup file {}: {err}. It is listed with a size of 0", e.path().display());
                            0
                        }
                    };
                    out.push(json!({ "device_id": dev.device_id, "file": name, "bytes": size }));
                }
            }
            out.sort_by(|a, b| b["file"].as_str().cmp(&a["file"].as_str()));
            ok(json!({ "backups": out }))
        }
        "get_backup" => {
            let dev = match target(rt, params) {
                Ok(d) => d,
                Err(e) => return e,
            };
            let name = params.get("file").and_then(Value::as_str).unwrap_or("");
            let path = match backup_file(rt, dev, name) {
                Ok(p) => p,
                Err(e) => return error(e),
            };
            match read_backup(&path, name) {
                Ok(b) => ok(json!({ "backup": b })),
                Err(e) => error(e),
            }
        }
        "restore" => {
            let dev = match target(rt, params) {
                Ok(d) => d,
                Err(e) => return e,
            };
            let backup = match (
                params.get("backup"),
                params.get("file").and_then(Value::as_str),
            ) {
                (Some(b), _) if b.is_object() => b.clone(),
                (_, Some(name)) => {
                    let path = match backup_file(rt, dev, name) {
                        Ok(p) => p,
                        Err(e) => return error(e),
                    };
                    match read_backup(&path, name) {
                        Ok(b) => b,
                        Err(e) => return error(e),
                    }
                }
                _ => return error("a `backup` or a kept `file`"),
            };
            let parts = controller::RestoreParts {
                presets: params
                    .get("presets")
                    .and_then(Value::as_bool)
                    .unwrap_or(true),
                settings: params
                    .get("settings")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
            };
            // What it holds now, first: a restore is undone with a restore.
            if let Err(e) = bridge::save_backup(rt, dev, "before-restore").await {
                return error(format!(
                    "couldn't back up what it holds now, so nothing was restored: {e}"
                ));
            }
            match controller::restore(&dev.host, &backup, parts).await {
                Ok(v) => {
                    rt.wake(&dev.device_id);
                    ok(v)
                }
                Err(e) => error(e),
            }
        }
        "copy_presets" => {
            let name = |k: &str| params.get(k).and_then(Value::as_str).unwrap_or("");
            let (Some(from), Some(to)) = (
                rt.device(name("from_device_id")).cloned(),
                rt.device(name("to_device_id")).cloned(),
            ) else {
                return error(
                    "`from_device_id` and `to_device_id`: two of this plugin's controllers",
                );
            };
            if from.device_id == to.device_id {
                return error("that's the same controller");
            }
            let file = match controller::presets_file(&from.host).await {
                Ok(f) => f,
                Err(e) => return error(format!("{}: {e}", from.name)),
            };
            if let Err(e) = bridge::save_backup(rt, &to, "before-copy").await {
                return error(format!(
                    "couldn't back up {} first, so nothing was copied: {e}",
                    to.name
                ));
            }
            match controller::upload_file(
                &to.host,
                "presets.json",
                serde_json::to_vec(&file).expect("a JSON value always serialises"),
            )
            .await
            {
                Ok(()) => {
                    rt.wake(&to.device_id);
                    ok(json!({ "copied": crate::presets::list(&file).len() }))
                }
                Err(e) => error(format!("{}: {e}", to.name)),
            }
        }
        "copy_preset" => {
            let name = |k: &str| params.get(k).and_then(Value::as_str).unwrap_or("");
            let (Some(from), Some(to)) = (
                rt.device(name("from_device_id")).cloned(),
                rt.device(name("to_device_id")).cloned(),
            ) else {
                return error("`from_device_id` and `to_device_id`: this plugin's controllers");
            };
            let Some(id) = params.get("preset_id").and_then(Value::as_u64) else {
                return error("`preset_id`: which preset");
            };
            let slot = params.get("to_preset_id").and_then(Value::as_u64);
            let source = match controller::presets_file(&from.host).await {
                Ok(f) => f,
                Err(e) => return error(format!("{}: {e}", from.name)),
            };
            let target = if from.device_id == to.device_id {
                source.clone()
            } else {
                match controller::presets_file(&to.host).await {
                    Ok(f) => f,
                    Err(e) => return error(format!("{}: {e}", to.name)),
                }
            };
            let (file, at) = match crate::presets::copy_one(
                &source,
                &target,
                id,
                slot,
                from.device_id == to.device_id,
            ) {
                Ok(x) => x,
                Err(e) => return error(e),
            };
            if let Err(e) = bridge::save_backup(rt, &to, "before-copy").await {
                return error(format!(
                    "couldn't back up {} first, so nothing was copied: {e}",
                    to.name
                ));
            }
            match controller::upload_file(
                &to.host,
                "presets.json",
                serde_json::to_vec(&file).expect("a JSON value always serialises"),
            )
            .await
            {
                Ok(()) => {
                    rt.wake(&to.device_id);
                    ok(json!({ "preset_id": at }))
                }
                Err(e) => error(format!("{}: {e}", to.name)),
            }
        }
        "firmware_status" => {
            let all = rt.firmware.lock().unwrap().clone();
            let devices: serde_json::Map<String, Value> = rt
                .cfg
                .devices
                .iter()
                .map(|d| {
                    let v = all
                        .get(&d.device_id)
                        .map(|s| s.view())
                        .unwrap_or(Value::Null);
                    (d.device_id.clone(), v)
                })
                .collect();
            ok(json!({ "channel": rt.cfg.wled.firmware_channel, "devices": devices }))
        }
        "check_firmware" => {
            // The one named (which must be one), else every one.
            let chosen: Vec<DeviceConfig> = if names_a_device(params) {
                match target(rt, params) {
                    Ok(d) => vec![d.clone()],
                    Err(e) => return e,
                }
            } else {
                rt.cfg.devices.clone()
            };
            let mut errors = Vec::new();
            for d in &chosen {
                if let Err(e) = firmware_check::check_now(rt, &d.device_id, &d.host).await {
                    errors.push(json!({ "device_id": d.device_id, "error": e }));
                }
            }
            let all = rt.firmware.lock().unwrap().clone();
            let devices: serde_json::Map<String, Value> = chosen
                .iter()
                .map(|d| {
                    (
                        d.device_id.clone(),
                        all.get(&d.device_id)
                            .map(|s| s.view())
                            .unwrap_or(Value::Null),
                    )
                })
                .collect();
            if errors.is_empty() {
                ok(json!({ "devices": devices, "errors": errors }))
            } else {
                // The statuses are current as far as they could be made; the
                // check itself didn't all work.
                let why: Vec<String> = errors
                    .iter()
                    .map(|e| {
                        format!(
                            "{}: {}",
                            e["device_id"].as_str().unwrap_or("?"),
                            e["error"].as_str().unwrap_or("?")
                        )
                    })
                    .collect();
                Some(json!({
                    "status": "error",
                    "error": format!("couldn't check {}", why.join("; ")),
                    "devices": devices,
                    "errors": errors,
                }))
            }
        }
        "firmware_file_begin" => {
            let dev = match target(rt, params) {
                Ok(d) => d.clone(),
                Err(e) => return e,
            };
            let version = params
                .get("version")
                .and_then(Value::as_str)
                .unwrap_or("from a file")
                .to_string();
            if let Err(e) = bridge::save_backup(rt, &dev, "before-file-install").await {
                return error(format!("couldn't back up first, so don't install: {e}"));
            }
            {
                let mut all = rt.firmware.lock().unwrap();
                let s = all.entry(dev.device_id.clone()).or_default();
                s.installing = Some(version);
                s.installing_since = Some(std::time::Instant::now());
                s.state = Some("installing".into());
                s.failure = None;
            }
            rt.expect_restart(&dev.device_id);
            rt.publish_firmware(&dev.device_id).await;
            ok(json!({ "host": dev.host }))
        }
        // A file sent through homeCore (the SDK's `file_path`): begin, send it,
        // end — the same steps the app used to take one by one.
        "install_firmware_file" => {
            let Some(path) = params.get("file_path").and_then(Value::as_str) else {
                return error("send the file with this action (no `file_path`)");
            };
            let image = match std::fs::read(path) {
                Ok(b) => b,
                Err(e) => return error(format!("reading the file: {e}")),
            };
            if let Err(e) = firmware::looks_like_image(&image) {
                return error(e);
            }
            let name = params
                .pointer("/upload/name")
                .and_then(Value::as_str)
                .filter(|n| !n.is_empty())
                .unwrap_or("firmware.bin")
                .to_string();
            let begun = Box::pin(run(rt, "firmware_file_begin", params)).await?;
            if begun["status"] == "error" {
                return Some(begun);
            }
            let sent = match target(rt, params) {
                Ok(d) => firmware::upload(&d.host, &name, image).await,
                Err(e) => return e,
            };
            let mut end = params.clone();
            if let Some(o) = end.as_object_mut() {
                o.insert("ok".into(), json!(sent.is_ok()));
                if let Err(e) = &sent {
                    o.insert("error".into(), json!(e.to_string()));
                }
            }
            Box::pin(run(rt, "firmware_file_end", &end)).await
        }
        "firmware_file_end" => {
            let dev = match target(rt, params) {
                Ok(d) => d.clone(),
                Err(e) => return e,
            };
            let sent = params.get("ok").and_then(Value::as_bool).unwrap_or(false);
            let want = params
                .get("version")
                .and_then(Value::as_str)
                .map(str::to_string);
            let outcome: Result<String, String> = if !sent {
                Err(params
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("the file wasn't taken")
                    .to_string())
            } else {
                match firmware::wait_back(&dev.host, Duration::from_secs(180)).await {
                    Ok(v) => match &want {
                        Some(w) if firmware::compare(&v, w) != std::cmp::Ordering::Equal => {
                            Err(format!("it came back running {v}, not {w}"))
                        }
                        _ => Ok(v),
                    },
                    Err(e) => Err(e.to_string()),
                }
            };
            {
                let mut all = rt.firmware.lock().unwrap();
                let s = all.entry(dev.device_id.clone()).or_default();
                s.installing = None;
                match &outcome {
                    Ok(v) => {
                        s.installed = Some(v.clone());
                        s.state = None;
                        s.failure = None;
                    }
                    Err(e) => {
                        s.state = Some("failed".into());
                        s.failure = Some(e.clone());
                    }
                }
            }
            rt.publish_firmware(&dev.device_id).await;
            rt.wake(&dev.device_id);
            match outcome {
                Ok(v) => ok(json!({ "running": v })),
                Err(e) => error(e),
            }
        }
        "add_device" => {
            let Some(host) = params
                .get("host")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|h| !h.is_empty())
            else {
                return error("the controller's `host`");
            };
            // It must be a WLED, and it says who it is.
            let info = match WledClient::new(host).get_json("/json/info").await {
                Ok(i) => i,
                Err(e) => return error(format!("no WLED answered at {host}: {e}")),
            };
            // Its local id is its MAC; its device id, the instance and that.
            let Some(mac) = crate::identity::mac_of(&info) else {
                return error(format!(
                    "{host} didn't say its MAC, so it can't be given a lasting id"
                ));
            };
            let hc_id = match rt.publisher.device_id(&mac) {
                Ok(id) => id,
                Err(e) => return error(e),
            };
            let name = params
                .get("name")
                .and_then(Value::as_str)
                .filter(|n| !n.trim().is_empty())
                .map(str::to_string)
                .or_else(|| info.get("name").and_then(Value::as_str).map(str::to_string))
                .unwrap_or_else(|| hc_id.clone());
            let area = params.get("area").and_then(Value::as_str);
            match config::devices::add(&rt.config_path, &mac, host, &name, area) {
                Ok(()) => ok(json!({ "device_id": hc_id, "name": name, "restart_required": true })),
                Err(e) => error(e),
            }
        }
        "update_device" => {
            let dev = match target(rt, params) {
                Ok(d) => d.clone(),
                Err(e) => return e,
            };
            let host = params.get("host").and_then(Value::as_str);
            let poll = match poll_param(params.get("poll_interval_secs")) {
                Ok(p) => p,
                Err(e) => return error(e),
            };
            let catalog = match params.get("catalog") {
                None => None,
                Some(Value::Null) => Some(None),
                Some(Value::String(s)) => Some(Some(s.as_str())),
                Some(other) => {
                    return error(format!(
                        "the catalogue is kept on the `controller` or in the `app`, not {other}"
                    ))
                }
            };
            match config::devices::update(&rt.config_path, &dev.local_id, host, poll, catalog) {
                Ok(()) => ok(json!({ "restart_required": true })),
                Err(e) => error(e),
            }
        }
        "remove_device" => {
            let dev = match target(rt, params) {
                Ok(d) => d.clone(),
                Err(e) => return e,
            };
            match config::devices::remove(&rt.config_path, &dev.local_id) {
                Ok(true) => ok(json!({ "removed": dev.device_id, "restart_required": true })),
                Ok(false) => error(format!("{} isn't in this plugin's config", dev.device_id)),
                Err(e) => error(e),
            }
        }
        "nodes" => {
            let dev = match target(rt, params) {
                Ok(d) => d,
                Err(e) => return e,
            };
            match WledClient::new(&dev.host).get_nodes().await {
                Ok(n) => ok(json!({ "nodes": n.get("nodes").cloned().unwrap_or(n) })),
                Err(e) => error(e),
            }
        }
        _ => {
            warn!(action, "homeCore asked for the action `{action}`, which this plugin does not have; it is answered as unknown");
            None
        }
    }
}

/// The actions the plugin always had.
fn legacy() -> Vec<Action> {
    vec![
        Action {
            id: "republish_devices".into(),
            label: "Republish devices".into(),
            description: Some(
                "Re-send every configured device's registration and \
                     capability schema. Use when a device has lost its \
                     controls in homeCore — schemas are published once at \
                     startup, so anything that dropped one could otherwise \
                     only be restored by restarting the plugin."
                    .into(),
            ),
            params: None,
            result: Some(json!({ "republished": { "type": "integer" } })),
            stream: false,
            cancelable: false,
            concurrency: Concurrency::default(),
            item_key: None,
            item_operations: None,
            requires_role: RequiresRole::User,
            // Two MQTT publishes per configured device and no network
            // round-trip to the hardware, so this is fast — but core's
            // 5s default is a budget for the whole action, and a house
            // with many strips should not be racing it.
            timeout_ms: Some(15_000),
            danger: false,
        },
        Action {
            id: "discover_devices".into(),
            label: "Discover devices".into(),
            description: Some(
                "Find WLED devices on the network. Browses mDNS \
                     (`_wled._tcp.local`) for instances on the local subnet — \
                     no configuration required — and also pulls the WLED-Sync \
                     peer list (`/json/nodes`) from any configured or \
                     mDNS-discovered node. Returns each instance so you can add \
                     it to `[[devices]]` in config.toml."
                    .into(),
            ),
            params: None,
            result: Some(json!({
                "discovered": { "type": "array" },
                "count": { "type": "integer" },
            })),
            stream: false,
            cancelable: false,
            concurrency: Concurrency::default(),
            item_key: None,
            item_operations: None,
            requires_role: RequiresRole::User,
            // Probes every seed host concurrently at ~3s each; 20s gives
            // ample headroom over core's default 5s window so an
            // unreachable WLED doesn't 504 the discovery.
            timeout_ms: Some(20_000),
            danger: false,
        },
        Action {
            id: "refresh_effects_palettes".into(),
            label: "Refresh effects + palettes".into(),
            description: Some(
                "Pull the effect-name and palette-name lists from \
                     each configured WLED device. Returns them per device \
                     so the UI / hc-mcp can show real names instead of \
                     opaque numbers. Effects + palettes change with \
                     firmware updates."
                    .into(),
            ),
            params: None,
            result: Some(json!({
                "devices": { "type": "object" },
            })),
            stream: false,
            cancelable: false,
            concurrency: Concurrency::default(),
            item_key: None,
            item_operations: None,
            requires_role: RequiresRole::User,
            // Two calls per device, now issued concurrently, at a 5s client
            // timeout each — so ~5s wall-clock however many devices there
            // are. 15s clears that and core's 5s default, which this used
            // to exceed on a single unreachable WLED.
            timeout_ms: Some(15_000),
            danger: false,
        },
        Action {
            id: "refresh_presets".into(),
            label: "Refresh presets".into(),
            description: Some(
                "Pull `/presets.json` from each configured device. \
                     Returns the preset name + id list so you can pick \
                     by name in the UI / hc-mcp."
                    .into(),
            ),
            params: None,
            result: Some(json!({
                "devices": { "type": "object" },
            })),
            stream: false,
            cancelable: false,
            concurrency: Concurrency::default(),
            item_key: None,
            item_operations: None,
            requires_role: RequiresRole::User,
            // One call per device, concurrent, 5s client timeout.
            timeout_ms: Some(15_000),
            danger: false,
        },
        Action {
            id: "reboot".into(),
            label: "Reboot devices".into(),
            description: Some(
                "Reboot every configured WLED device by hitting the \
                     legacy `/win&RB=1` endpoint. Use sparingly — \
                     interrupts active effects on every device. Optional \
                     `host` param to target a single device by IP or id."
                    .into(),
            ),
            params: Some(json!({
                "host": {
                    "type": "string",
                    "description": "One WLED's IP/hostname or homeCore id; reboots every configured device if omitted",
                },
            })),
            result: Some(json!({
                "rebooted": { "type": "array" },
            })),
            stream: false,
            cancelable: false,
            concurrency: Concurrency::default(),
            item_key: None,
            item_operations: None,
            requires_role: RequiresRole::Admin,
            // A rebooting WLED may not answer the request that told it to
            // reboot; concurrent, but still bounded well past core's 5s.
            timeout_ms: Some(15_000),
            danger: true,
        },
    ]
}

/// Whether a reboot request certainly failed: it couldn't be sent, or the
/// controller answered it with an error. A request sent but left without an
/// answer (timed out, cut off) is a controller going down before answering,
/// as a rebooting WLED may — not a failure.
fn reboot_refused(e: &anyhow::Error) -> bool {
    match e.downcast_ref::<reqwest::Error>() {
        Some(r) => r.is_connect() || r.is_builder() || r.is_status(),
        None => true,
    }
}

/// `update_device`'s `poll_interval_secs`: left out (unchanged), `null` (back
/// to the default), or a whole number of seconds, 1 or more — as a number or
/// as text, as a form may send it. Anything else is refused rather than read
/// as `null`, which would quietly drop the interval set.
fn poll_param(v: Option<&Value>) -> Result<Option<Option<u64>>, String> {
    let secs = match v {
        None => return Ok(None),
        Some(Value::Null) => return Ok(Some(None)),
        Some(Value::Number(n)) => n.as_u64(),
        Some(Value::String(s)) if s.trim().is_empty() => return Ok(Some(None)),
        Some(Value::String(s)) => s.trim().parse::<u64>().ok(),
        Some(_) => None,
    };
    match secs {
        Some(s) if s >= 1 => Ok(Some(Some(s))),
        _ => Err(format!(
            "`poll_interval_secs` is a whole number of seconds, 1 or more, not {}",
            v.map(Value::to_string).unwrap_or_default()
        )),
    }
}

/// The devices a `reboot` reaches: the one its `host` names — by address or
/// homeCore id — or, with no `host`, every one.
fn reboot_targets<'a>(
    params: &serde_json::Value,
    devices: &'a [config::DeviceConfig],
) -> Result<Vec<&'a config::DeviceConfig>, String> {
    let target = params
        .get("host")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|h| !h.is_empty());
    let chosen: Vec<_> = devices
        .iter()
        .filter(|d| target.is_none_or(|t| d.host == t || d.is(t)))
        .collect();
    match target {
        Some(t) if chosen.is_empty() => Err(format!("no WLED device is {t}")),
        _ => Ok(chosen),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn backups_of_an_unknown_controller_are_refused_not_all_listed() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg: crate::config::WledConfig = toml::from_str(&format!(
            "[wled]\nbackups_dir = {:?}\n\
             [[devices]]\nhost = \"192.0.2.1\"\nhc_id = \"a\"\nname = \"A\"\n\
             [[devices]]\nhost = \"192.0.2.2\"\nhc_id = \"b\"\nname = \"B\"\n",
            dir.path().display().to_string()
        ))
        .unwrap();
        for (d, id) in cfg.devices.iter_mut().zip(["a", "b"]) {
            d.local_id = id.into();
            d.device_id = format!("wled.{id}");
            std::fs::create_dir_all(dir.path().join(id)).unwrap();
            std::fs::write(dir.path().join(id).join(format!("{id}-1.json")), "{}").unwrap();
        }
        let rt = Runtime::new(
            cfg,
            "",
            plugin_sdk_rs::DevicePublisher::test_instance("plugin.wled"),
            plugin_sdk_rs::PluginNotices::test_instance(),
        );
        let list = |p: Value| {
            let rt = &rt;
            async move { run(rt, "list_backups", &p).await.unwrap() }
        };
        let all = list(json!({})).await;
        assert_eq!(all["backups"].as_array().unwrap().len(), 2, "{all}");
        let one = list(json!({ "device_id": "wled.b" })).await;
        assert_eq!(one["backups"].as_array().unwrap().len(), 1, "{one}");
        assert_eq!(one["backups"][0]["device_id"], "wled.b");
        let unknown = list(json!({ "device_id": "wled.nope" })).await;
        assert_eq!(unknown["status"], "error", "{unknown}");
    }

    #[tokio::test]
    async fn a_reboot_that_couldnt_be_sent_failed_one_left_unanswered_didnt() {
        // Nothing listening: it couldn't be sent.
        let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = closed.local_addr().unwrap().port();
        drop(closed);
        let quick = reqwest::Client::builder()
            .timeout(Duration::from_millis(200))
            .build()
            .unwrap();
        let e = quick
            .get(format!("http://127.0.0.1:{port}/win&RB=1"))
            .send()
            .await
            .unwrap_err();
        assert!(reboot_refused(
            &anyhow::Error::new(e).context("GET /win&RB=1")
        ));
        // Taken, but never answered: it went down to reboot.
        let silent = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = silent.local_addr().unwrap();
        let hold = tokio::spawn(async move {
            let (_s, _) = silent.accept().await.unwrap();
            tokio::time::sleep(Duration::from_secs(5)).await;
        });
        let e = quick
            .get(format!("http://{addr}/win&RB=1"))
            .send()
            .await
            .unwrap_err();
        assert!(!reboot_refused(
            &anyhow::Error::new(e).context("GET /win&RB=1")
        ));
        hold.abort();
        // The controller answered with an error.
        assert!(reboot_refused(&anyhow::anyhow!("WLED reboot failed: 500")));
    }

    #[test]
    fn a_poll_interval_as_text_is_read_and_a_bad_one_refused() {
        assert_eq!(poll_param(None), Ok(None));
        assert_eq!(poll_param(Some(&json!(null))), Ok(Some(None)));
        assert_eq!(poll_param(Some(&json!(30))), Ok(Some(Some(30))));
        // A form's text: read, not taken as "back to the default".
        assert_eq!(poll_param(Some(&json!("30"))), Ok(Some(Some(30))));
        assert_eq!(poll_param(Some(&json!(" 45 "))), Ok(Some(Some(45))));
        assert_eq!(poll_param(Some(&json!(""))), Ok(Some(None)));
        for bad in [
            json!("soon"),
            json!(0),
            json!("0"),
            json!(-5),
            json!(2.5),
            json!(true),
        ] {
            assert!(poll_param(Some(&bad)).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_reboot_with_a_host_reaches_only_that_device() {
        let dev = |host: &str, id: &str| DeviceConfig {
            host: host.into(),
            local_id: id.into(),
            device_id: format!("wled.{id}"),
            name: id.into(),
            area: None,
            poll_interval_secs: None,
            catalog: None,
        };
        let devices = [
            dev("10.0.0.1", "20500d54366c"),
            dev("10.0.0.2", "20e7c86ace04"),
        ];
        let hosts = |p: Value| -> Vec<String> {
            reboot_targets(&p, &devices)
                .unwrap()
                .into_iter()
                .map(|d| d.host.clone())
                .collect()
        };
        assert_eq!(
            hosts(json!({ "action": "reboot", "host": "10.0.0.2" })),
            ["10.0.0.2"]
        );
        assert_eq!(hosts(json!({ "host": "wled.20500d54366c" })), ["10.0.0.1"]);
        assert_eq!(hosts(json!({ "host": "20500d54366c" })), ["10.0.0.1"]);
        // An id from before 0.3 names no controller.
        assert!(reboot_targets(&json!({ "host": "wled_6ace04" }), &devices).is_err());
        assert_eq!(hosts(json!({ "action": "reboot" })).len(), 2);
        assert_eq!(hosts(json!({ "host": " " })).len(), 2);
        assert!(reboot_targets(&json!({ "host": "10.9.9.9" }), &devices).is_err());
    }

    /// Every action talks to at least one controller, and core gives an
    /// action that declares no `timeout_ms` five seconds — one unreachable
    /// controller spends it all, and the caller sees a 504.
    #[test]
    fn every_action_declares_more_than_cores_default_window() {
        const CORE_DEFAULT_MS: u64 = 5_000;
        let m = manifest();
        assert!(!m.actions.is_empty());
        let mut ids: Vec<&str> = m.actions.iter().map(|a| a.id.as_str()).collect();
        for a in &m.actions {
            assert!(
                a.timeout_ms.unwrap_or(CORE_DEFAULT_MS) > CORE_DEFAULT_MS,
                "action '{}' declares timeout_ms {:?}",
                a.id,
                a.timeout_ms
            );
        }
        ids.sort();
        let n = ids.len();
        ids.dedup();
        assert_eq!(ids.len(), n, "an action id is declared twice");
    }

    /// What changes a controller, or its settings, is an admin's.
    #[test]
    fn what_changes_a_controller_is_for_admins() {
        for a in manifest().actions {
            let admin = matches!(a.requires_role, RequiresRole::Admin);
            if a.danger {
                assert!(admin, "{} is dangerous but open to every user", a.id);
            }
        }
    }
}
