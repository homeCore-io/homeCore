//! Bridge: each controller's live state, over its WebSocket (or polling when
//! it has none), and every command sent to it.
//!
//! **Light state is published as a *partial*, never a full state.** A full
//! publish replaces the retained document, and `bridge_info` merges the
//! read-only attributes — LED layout, WiFi signal, presets, firmware — onto
//! that same device on its own slow tick. Publishing the light state whole
//! would delete them all until the next refresh. `state::attributes` emits a
//! fixed key set, so a partial says exactly as much and disturbs nothing else.

use std::time::Duration;

use anyhow::{Context, Result};
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::sync::mpsc;
use tokio::time::interval;
use tokio_tungstenite::{connect_async, tungstenite::Message};
use tracing::{debug, info, warn};

use crate::command::{self, Strip};
use crate::config::DeviceConfig;
use crate::retry::{self, Repeat, Retry};
use crate::runtime::Runtime;
use crate::wled::WledClient;
use crate::{controller, firmware, presets, state};

pub async fn run(rt: Runtime, mut cmd_rx: mpsc::Receiver<(String, Value)>) {
    for dev in rt.cfg.devices.clone() {
        let poll_secs = dev
            .poll_interval_secs
            .unwrap_or(rt.cfg.wled.poll_interval_secs);
        let rt = rt.clone();
        tokio::spawn(async move {
            let ws = startup_device(&rt, &dev).await;
            if ws {
                run_websocket(rt, dev, poll_secs).await;
            } else {
                run_poller(rt, dev, poll_secs).await;
            }
        });
    }

    info!(
        devices = rt.cfg.devices.len(),
        "Started: looking after {} WLED controller(s) and waiting for commands from homeCore",
        rt.cfg.devices.len()
    );

    // One queue per controller: its commands are sent one after another, in
    // the order they came. A command being tried again must not land after a
    // later one ("on" retried after an "off" that went through would leave it
    // on). Different controllers still take commands side by side.
    let mut queues: std::collections::HashMap<String, mpsc::UnboundedSender<Queued>> =
        std::collections::HashMap::new();
    while let Some((hc_id, cmd)) = cmd_rx.recv().await {
        let Some(dev) = rt.device(&hc_id).cloned() else {
            warn!(hc_id, "homeCore sent a command for {hc_id}, which is not a WLED controller in this plugin's settings; it is answered as not found");
            let said = plugin_sdk_rs::CommandResult::failed(
                "not_found",
                "This WLED isn't one the plugin looks after any more.",
            )
            .for_command(&cmd);
            if let Err(e) = rt.publisher.publish_command_result(&hc_id, &said).await {
                warn!(hc_id, error = %e, "Could not send the not found answer for the command to {hc_id}: {e}. homeCore gets no answer for that command");
            }
            continue;
        };
        let queue = queues.entry(dev.device_id.clone()).or_insert_with(|| {
            let (tx, rx) = mpsc::unbounded_channel();
            tokio::spawn(run_queue(rt.clone(), dev.clone(), rx));
            tx
        });
        let queued = Queued {
            cmd,
            came: tokio::time::Instant::now(),
        };
        if let Err(mpsc::error::SendError(queued)) = queue.send(queued) {
            // Only if its queue's task ended, which it doesn't on its own:
            // a fresh one takes this command.
            warn!(hc_id = %dev.device_id, "The command queue for WLED {} had stopped; starting a new one for this command", dev.name);
            let (tx, rx) = mpsc::unbounded_channel();
            tokio::spawn(run_queue(rt.clone(), dev.clone(), rx));
            let _ = tx.send(queued);
            queues.insert(dev.device_id.clone(), tx);
        }
    }
}

/// A command waiting its turn, and when it came.
struct Queued {
    cmd: Value,
    came: tokio::time::Instant,
}

/// One controller's commands, one at a time, in order.
///
/// A command that waited past [`retry::COMMAND_DEADLINE`] behind earlier ones
/// (the controller wasn't answering) is not sent: played late, a backlog of
/// old on/offs would leave the lights as the last stale one said. And a
/// command's `cmd/result` is sent only within [`retry::RESULT_WINDOW`]: core
/// has stopped waiting by then (it shows the command as not confirmed), and a
/// late result would settle the next command it holds instead.
async fn run_queue(rt: Runtime, dev: DeviceConfig, mut rx: mpsc::UnboundedReceiver<Queued>) {
    while let Some(Queued { cmd, came }) = rx.recv().await {
        let waited = came.elapsed();
        if waited > retry::COMMAND_DEADLINE {
            warn!(hc_id = %dev.device_id, host = %dev.host, waited_s = waited.as_secs(), cmd = %cmd, "Not sending a command to WLED {} at {}: it waited {} s behind earlier commands the controller didn't answer, and sent now it could undo what came after. homeCore has already stopped waiting for it", dev.name, dev.host, waited.as_secs());
            continue;
        }
        {
            debug!(hc_id = %dev.device_id, cmd = ?cmd, "Executing command");
            // Said, so the rule run or person that sent it learns now. A
            // command that worked is confirmed by the state published for it
            // (`publish_now`) where there is one; once this plugin has sent a
            // `cmd/result`, core waits for one of the two for every command.
            let said = match handle_command_until(&rt, &dev, &cmd, came + retry::COMMAND_DEADLINE)
                .await
            {
                Ok(Done::Echoed) => None,
                Ok(Done::Unsaid) => Some(plugin_sdk_rs::CommandResult::ok().for_command(&cmd)),
                Err(e) => {
                    warn!(hc_id = %dev.device_id, host = %dev.host, error = %e, "Command to WLED {} at {} failed: {e:#}. The failure is sent back to homeCore", dev.name, dev.host);
                    Some(
                        plugin_sdk_rs::CommandResult::failed(error_code(&e), format!("{e:#}"))
                            .for_command(&cmd),
                    )
                }
            };
            let took = came.elapsed();
            // A late answer naming its command settles only that one (core
            // logs it); one naming none (a core from before command ids)
            // would settle the next command, so it isn't sent.
            let unnamed = said.as_ref().is_some_and(|s| s.command_id.is_none());
            if unnamed && took > retry::RESULT_WINDOW {
                // Its outcome is in the log above (a failure is a warning).
                info!(hc_id = %dev.device_id, took_ms = took.as_millis() as u64, "Not sending the result of a command to WLED {} to homeCore: it took {} s, so homeCore has stopped waiting and shows it as not confirmed, and a result now could settle a later command instead", dev.name, took.as_secs());
            } else if let Some(said) = said {
                if let Err(e) = rt
                    .publisher
                    .publish_command_result(&dev.device_id, &said)
                    .await
                {
                    debug!(hc_id = %dev.device_id, error = %e, "Could not publish the command result");
                }
            }
        }
    }
}

/// How a command that worked is confirmed to core.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Done {
    /// By state published for it, carrying its correlation.
    Echoed,
    /// By nothing yet: a `cmd/result` says it worked.
    Unsaid,
}

impl Done {
    fn from_echo(echoed: bool) -> Self {
        if echoed {
            Done::Echoed
        } else {
            Done::Unsaid
        }
    }
}

/// A command that can't be sent as asked: a word WLED doesn't take, or a
/// value it can't.
#[derive(Debug)]
pub struct Refused(pub String);

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Refused {}

/// The `cmd/result` code for why a command failed.
pub fn error_code(e: &anyhow::Error) -> &'static str {
    if e.downcast_ref::<Refused>().is_some() {
        return "invalid_params";
    }
    let unreachable = e.chain().any(|c| {
        c.downcast_ref::<reqwest::Error>()
            .is_some_and(|r| r.is_connect() || r.is_timeout() || r.is_request())
    });
    if unreachable {
        "unreachable"
    } else {
        "rejected"
    }
}

/// Publish the controller's state, as it is now, with where the change came
/// from when a command caused it. Whether it was published.
async fn publish_now(rt: &Runtime, dev: &DeviceConfig, cause: Option<&Value>) -> bool {
    let client = WledClient::new(&dev.host);
    let Ok((st, info)) = client.get_state_info().await else {
        return false;
    };
    let attrs = state::attributes(&st, info.as_ref());
    let r = match cause {
        Some(cmd) => {
            rt.publisher
                .publish_state_partial_for_command(
                    &dev.device_id,
                    &attrs,
                    cmd,
                    rt.publisher.plugin_id(),
                )
                .await
        }
        None => {
            rt.publisher
                .publish_state_partial(&dev.device_id, &attrs)
                .await
        }
    };
    if let Err(e) = &r {
        warn!(hc_id = %dev.device_id, error = %e, "Could not send WLED {} ({})'s state to homeCore after a command: {e}. It is sent with its next state change or poll", dev.name, dev.device_id);
    }
    r.is_ok()
}

/// One command, of any kind.
#[cfg(test)]
async fn handle_command(rt: &Runtime, dev: &DeviceConfig, cmd: &Value) -> Result<Done> {
    let until = tokio::time::Instant::now() + retry::COMMAND_DEADLINE;
    handle_command_until(rt, dev, cmd, until).await
}

/// One command, tried again (as the settings say) until `until` at most.
async fn handle_command_until(
    rt: &Runtime,
    dev: &DeviceConfig,
    cmd: &Value,
    until: tokio::time::Instant,
) -> Result<Done> {
    let client = WledClient::new(&dev.host);
    let retry = Retry::from_config(&rt.cfg.wled).until(until);
    let action = cmd.get("action").and_then(Value::as_str);
    let slot = |k: &str| cmd.get(k).and_then(Value::as_u64);

    let body = match action {
        // Long: runs on its own, saying how it goes as alerts.
        Some("install_firmware") => {
            let version = cmd
                .get("version")
                .and_then(Value::as_str)
                .map(str::to_string);
            let rt = rt.clone();
            let dev = dev.clone();
            tokio::spawn(async move { install(&rt, &dev, version).await });
            return Ok(Done::Unsaid);
        }
        // Both rewrite presets.json rather than "save" through the state:
        // WLED applies a request's `seg` before it saves the preset, so a
        // save would also change what the strip is showing (`json.cpp`) —
        // and saving a playlist that way starts it. The file is what WLED's
        // own file editor writes. When the controller's settings are locked
        // with a PIN it can't be written, and the save is used instead.
        Some("save_playlist") => {
            // The whole file is written back: one that couldn't be read
            // would be written back as only this playlist.
            let mut file = retry::run(retry, dev, "GET /presets.json", Repeat::Safe, || {
                client.get_presets()
            })
            .await
            .context("the controller's presets couldn't be read, so nothing was saved")?;
            let at = match cmd.get("slot").filter(|v| !v.is_null()) {
                Some(v) => v
                    .as_u64()
                    .filter(|s| (1..=250).contains(s))
                    .with_context(|| format!("{v} isn't a preset slot (1–250)"))?,
                None => presets::free_slot(&file).context("every preset slot is taken")?,
            };
            let name = cmd
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("Playlist");
            let view = cmd.get("playlist").unwrap_or(&Value::Null);
            let wire =
                presets::playlist_wire(view).context("a playlist needs at least one step")?;
            let start = cmd.get("start").and_then(Value::as_bool) == Some(true);
            file[at.to_string()] = json!({ "n": name, "on": true, "playlist": wire });
            match rewrite_presets(retry, dev, &file).await {
                Ok(()) => {
                    if start {
                        let body = json!({ "ps": at });
                        retry::run(retry, dev, "POST /json/state", Repeat::Safe, || {
                            client.post_state(&body)
                        })
                        .await?;
                    }
                    let echoed = publish_now(rt, dev, Some(cmd)).await;
                    rt.wake(&dev.device_id);
                    return Ok(Done::from_echo(echoed));
                }
                Err(e) => {
                    warn!(hc_id = %dev.device_id, error = %e, "Could not write presets.json on WLED {} at {} to save a playlist: {e}. Saving it through the state instead, which also starts it", dev.name, dev.host);
                    presets::save_playlist_body(at, name, view)
                        .context("a playlist needs at least one step")?
                }
            }
        }
        Some("rename_preset") => {
            let at = slot("preset_id").context("which preset: `preset_id`")?;
            let mut file = retry::run(retry, dev, "GET /presets.json", Repeat::Safe, || {
                client.get_presets()
            })
            .await?;
            let existing = file
                .get(at.to_string())
                .filter(|p| p.as_object().is_some_and(|o| !o.is_empty()))
                .cloned()
                .context("no such preset")?;
            let name = cmd
                .get("name")
                .and_then(Value::as_str)
                .context("a new `name`")?;
            let ql = cmd.get("quick_label").and_then(Value::as_str);
            let mut renamed = existing.clone();
            renamed["n"] = json!(name);
            match ql {
                Some(q) if !q.is_empty() => renamed["ql"] = json!(q),
                Some(_) => {
                    if let Some(o) = renamed.as_object_mut() {
                        o.remove("ql");
                    }
                }
                None => {}
            }
            file[at.to_string()] = renamed;
            match rewrite_presets(retry, dev, &file).await {
                Ok(()) => {
                    rt.wake(&dev.device_id);
                    return Ok(Done::Unsaid);
                }
                Err(e) => {
                    warn!(hc_id = %dev.device_id, error = %e, "Could not write presets.json on WLED {} at {} to rename preset {at}: {e}. Renaming it through the state instead, which also applies it", dev.name, dev.host);
                    presets::rename_body(at, &existing, name, ql)
                }
            }
        }
        Some("set_power_on_preset") => {
            // In the settings, not the state: what it starts with.
            let ps = cmd.get("preset_id").and_then(Value::as_i64).unwrap_or(0);
            let mut def = json!({ "ps": ps.max(0) });
            if let Some(on) = cmd.get("on").and_then(Value::as_bool) {
                def["on"] = json!(on);
            }
            apply_settings(retry, dev, &json!({ "def": def })).await?;
            rt.wake(&dev.device_id);
            return Ok(Done::Unsaid);
        }
        Some("restart") => {
            rt.expect_restart(&dev.device_id);
            json!({ "rb": true })
        }
        _ => {
            // Nothing of a command is sent when any of it can't be.
            if let Some(why) = command::refused(cmd) {
                return Err(Refused(why).into());
            }
            // The power-on settings, written by the names they are published
            // under: the controller's settings, not its state.
            let mut def = serde_json::Map::new();
            match cmd.get("power_on_preset_id") {
                None => {}
                Some(v) => match v.as_u64().or_else(|| v.is_null().then_some(0)) {
                    Some(ps) => {
                        def.insert("ps".into(), json!(ps.min(250)));
                    }
                    None => {
                        return Err(Refused(format!(
                            "`power_on_preset_id` takes a preset's number, not {v}"
                        ))
                        .into())
                    }
                },
            }
            match cmd.get("power_on") {
                None => {}
                Some(Value::Bool(on)) => {
                    def.insert("on".into(), json!(on));
                }
                Some(v) => {
                    return Err(Refused(format!("`power_on` takes true or false, not {v}")).into())
                }
            }
            if !def.is_empty() {
                apply_settings(retry, dev, &json!({ "def": def })).await?;
                let mut said = json!({});
                if let Some(ps) = def.get("ps").and_then(Value::as_u64) {
                    said["power_on_preset_id"] = if ps > 0 { json!(ps) } else { Value::Null };
                }
                if let Some(on) = def.get("on") {
                    said["power_on"] = on.clone();
                }
                let echoed = rt
                    .publisher
                    .publish_state_partial_for_command(
                        &dev.device_id,
                        &said,
                        cmd,
                        rt.publisher.plugin_id(),
                    )
                    .await
                    .is_ok();
                rt.wake(&dev.device_id);
                let says_more = cmd.as_object().is_some_and(|o| {
                    o.keys().any(|k| {
                        !k.starts_with('_') && k != "power_on_preset_id" && k != "power_on"
                    })
                });
                if !says_more {
                    return Ok(Done::from_echo(echoed));
                }
            }
            // Unread, the strip would look like it had no segments: "all"
            // would reach none, and a new segment would take id 0 and
            // replace the first one. So a failed read fails the command.
            let strip = if command::needs_state(cmd) || is_identify(cmd) {
                retry::run(retry, dev, "GET /json/state", Repeat::Safe, || {
                    client.get_state()
                })
                .await
                .map(|s| Strip::from_state(&s))
                .context("couldn't read its segments, which this command needs")?
            } else {
                Strip::default()
            };
            if is_identify(cmd) {
                return identify(rt, dev, &client, retry, &strip, cmd).await;
            }
            match command::build(cmd, &strip) {
                Some(b) => b,
                None => {
                    // `_hc` is homeCore's, not a word.
                    let words: Vec<&str> = cmd
                        .as_object()
                        .map(|o| {
                            o.keys()
                                .map(String::as_str)
                                .filter(|k| !k.starts_with('_'))
                                .collect()
                        })
                        .unwrap_or_default();
                    return Err(Refused(format!(
                        "nothing here is something a WLED takes: {}",
                        words.join(", ")
                    ))
                    .into());
                }
            }
        }
    };

    let presets_changed = body.get("psave").is_some() || body.get("pdel").is_some();
    retry::run(
        retry,
        dev,
        "POST /json/state",
        Repeat::of_state(&body),
        || client.post_state(&body),
    )
    .await?;
    if body.get("rb").is_some() {
        return Ok(Done::Unsaid);
    }
    let echoed = publish_now(rt, dev, Some(cmd)).await;
    if presets_changed {
        // WLED writes the file after answering; give it a moment.
        tokio::time::sleep(Duration::from_millis(800)).await;
        rt.wake(&dev.device_id);
    }
    Ok(Done::from_echo(echoed))
}

/// Replace the controller's presets file. The whole file each time, so
/// sending it again does no harm.
async fn rewrite_presets(retry: Retry, dev: &DeviceConfig, file: &Value) -> Result<()> {
    let bytes = serde_json::to_vec(file)?;
    retry::run(retry, dev, "POST /upload", Repeat::Safe, || {
        controller::upload_file(&dev.host, "presets.json", bytes.clone())
    })
    .await
}

/// Merge settings into the controller's own. Plain values, so sending them
/// again does no harm.
async fn apply_settings(retry: Retry, dev: &DeviceConfig, patch: &Value) -> Result<()> {
    retry::run(retry, dev, "POST /json/cfg", Repeat::Safe, || {
        controller::apply_settings(&dev.host, patch)
    })
    .await
}

fn is_identify(cmd: &Value) -> bool {
    cmd.get("identify").and_then(Value::as_bool) == Some(true)
        || cmd.get("action").and_then(Value::as_str) == Some("identify")
}

/// Flash it white for three seconds, then put back what it was showing.
/// Identified again during the flash, it puts back what it showed before the
/// first, not the white.
async fn identify(
    rt: &Runtime,
    dev: &DeviceConfig,
    client: &WledClient,
    retry: Retry,
    strip: &Strip,
    cmd: &Value,
) -> Result<Done> {
    // Without what it shows now it couldn't be put back: no flash.
    let now = retry::run(retry, dev, "GET /json/state", Repeat::Safe, || {
        client.get_state()
    })
    .await
    .context("couldn't read what it shows, to put it back after the flash")?;
    let flash = command::build(&json!({ "identify": true }), strip).context("identify")?;
    let turn = rt.identify_begin(&dev.device_id, now);
    let sent = retry::run(
        retry,
        dev,
        "POST /json/state",
        Repeat::of_state(&flash),
        || client.post_state(&flash),
    )
    .await;
    if let Err(e) = sent {
        // Not flashed, as far as is known. An earlier identify may still be
        // flashing and now leaves the putting back to this one: do it now.
        if let Some(before) = rt.identify_end(&dev.device_id, turn) {
            if let Err(e) = client
                .post_state(&command::restore_after_identify(&before))
                .await
            {
                warn!(hc_id = %dev.device_id, error = %e, "Could not put back what WLED {} at {} showed before identifying (the flash itself failed too): {e}. It may stay as the earlier identify left it; set it again", dev.name, dev.host);
            }
        }
        return Err(e);
    }
    tokio::time::sleep(Duration::from_secs(3)).await;
    if let Some(before) = rt.identify_end(&dev.device_id, turn) {
        let back = command::restore_after_identify(&before);
        retry::run(
            retry,
            dev,
            "POST /json/state",
            Repeat::of_state(&back),
            || client.post_state(&back),
        )
        .await
        .context("flashed, but couldn't put back what it showed")?;
    }
    Ok(Done::from_echo(publish_now(rt, dev, Some(cmd)).await))
}

/// Install firmware `version` (the newest on offer when left out): back up,
/// download, send, wait for it to come back, and check what it runs.
async fn install(rt: &Runtime, dev: &DeviceConfig, version: Option<String>) {
    let hc_id = dev.device_id.clone();
    // One at a time: the update alert stays up through an install, so its
    // button can be pressed again meanwhile.
    if let Some(v) = rt
        .firmware
        .lock()
        .unwrap()
        .get(&hc_id)
        .and_then(|s| s.installing.clone())
    {
        warn!(hc_id = %hc_id, installing = %v, "Not installing firmware on WLED {} ({}): firmware {v} is already being installed on it. Wait for that install to end", dev.name, dev.host);
        return;
    }
    let set = |f: &dyn Fn(&mut firmware::Status)| {
        let mut all = rt.firmware.lock().unwrap();
        f(all.entry(hc_id.clone()).or_default());
    };
    let result: Result<String> = async {
        let (installed, release, repo) = firmware::identify(&dev.host).await?;
        let release = release.context("the controller doesn't say which build it is")?;
        let repo = repo.unwrap_or_else(|| "wled/WLED".into());
        let releases = firmware::fetch_releases(&repo).await?;
        let all = firmware::offers(&releases, &release, firmware::Channel::Nightly);
        let offer = match &version {
            Some(v) => all.iter().find(|o| &o.version == v),
            None => firmware::offers(&releases, &release, rt.cfg.wled.firmware_channel())
                .first()
                .and_then(|best| all.iter().find(|o| o.version == best.version)),
        }
        .cloned()
        .with_context(|| match &version {
            Some(v) => format!("{repo} has no {v} for {release}"),
            None => format!("{repo} has nothing for {release}"),
        })?;
        if offer.version == installed {
            anyhow::bail!("it already runs {installed}");
        }
        set(&|s| {
            s.installing = Some(offer.version.clone());
            s.installing_since = Some(std::time::Instant::now());
            s.state = Some("installing".into());
            s.failure = None;
        });
        rt.publish_firmware(&hc_id).await;
        info!(hc_id = %hc_id, from = %installed, to = %offer.version, "Installing firmware {} on WLED {} at {} (it runs {installed}): backing up first, then downloading and sending it", offer.version, dev.name, dev.host);

        // A backup first, kept beside the plugin's config.
        let saved = save_backup(rt, dev, &format!("before-{}", offer.version)).await;
        if let Err(e) = &saved {
            anyhow::bail!("couldn't back up first, so didn't install: {e}");
        }
        let image = firmware::download(&offer.url).await?;
        rt.expect_restart(&hc_id);
        firmware::upload(&dev.host, &offer.asset, image).await?;
        let now = firmware::wait_back(&dev.host, Duration::from_secs(180)).await?;
        if firmware::compare(&now, &offer.version) != std::cmp::Ordering::Equal {
            anyhow::bail!("it came back running {now}, not {}", offer.version);
        }
        Ok(now)
    }
    .await;

    match result {
        Ok(now) => {
            info!(hc_id = %hc_id, version = %now, "Firmware {now} installed on WLED {} at {}; it came back running it", dev.name, dev.host);
            set(&|s| {
                s.installed = Some(now.clone());
                s.installing = None;
                s.state = None;
                s.failure = None;
            });
        }
        Err(e) => {
            warn!(hc_id = %hc_id, error = %e, "Firmware install on WLED {} at {} failed: {e:#}. The failure is shown on its firmware status; it can be tried again", dev.name, dev.host);
            let why = e.to_string();
            set(&|s| {
                s.installing = None;
                s.state = Some("failed".into());
                s.failure = Some(why.clone());
            });
        }
    }
    rt.publish_firmware(&hc_id).await;
    rt.wake(&hc_id);
}

/// Take a backup of the controller and keep it in the plugin's backups
/// folder. Its file name, or why not.
pub async fn save_backup(rt: &Runtime, dev: &DeviceConfig, why: &str) -> Result<String> {
    let backup = controller::backup(&dev.host).await?;
    let dir = rt
        .cfg
        .wled
        .backups_path(&rt.config_path)
        .join(&dev.local_id);
    std::fs::create_dir_all(&dir)?;
    let stamp = chrono::Utc::now().format("%Y%m%dT%H%M%SZ");
    let name = format!("{stamp}-{why}.json");
    std::fs::write(dir.join(&name), serde_json::to_vec_pretty(&backup)?)?;
    Ok(name)
}

/// Fetch initial state and publish availability. Registration is handled in
/// main.rs before the bridge starts. True when the controller has a
/// WebSocket.
async fn startup_device(rt: &Runtime, dev: &DeviceConfig) -> bool {
    let client = WledClient::new(&dev.host);
    match client.get_info().await {
        Ok(info) => {
            info!(
                hc_id    = %dev.device_id,
                host     = %dev.host,
                ver      = %info.ver,
                leds     = info.leds.count,
                effects  = info.fxcount,
                palettes = info.palcount,
                ws       = info.ws,
                "WLED {} at {} answered at startup: firmware {}, {} LEDs; it is online", dev.name, dev.host, info.ver, info.leds.count
            );
            rt.mark(dev, true).await;
            publish_now(rt, dev, None).await;
            info.ws >= 0
        }
        Err(e) => {
            warn!(hc_id = %dev.device_id, host = %dev.host, error = %e, "WLED {} at {} did not answer at startup: {e}. Marked offline; its WebSocket is tried anyway, falling back to polling, and it comes back online when it answers", dev.name, dev.host);
            rt.mark(dev, false).await;
            // Try its WebSocket anyway: a controller that was off at startup
            // still has one when it comes up, and the loop below falls back
            // to polling while it can't connect.
            true
        }
    }
}

/// How often an open WebSocket is pinged. WLED answers a ping with a pong.
const WS_PING_EVERY: Duration = Duration::from_secs(30);
/// Nothing at all heard for this long, pongs included: the connection is dead.
const WS_SILENT_AFTER: Duration = Duration::from_secs(75);
/// How long connecting and the WebSocket handshake may take. A controller
/// that accepts the TCP connection and then never answers the upgrade (an
/// ESP in a bad state) otherwise holds this device's loop for ever: no
/// state, no poll fallback, no reconnect.
const WS_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

type WsStream =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// Open the WebSocket, giving up after `limit`.
async fn connect_ws(url: &str, limit: Duration) -> Result<WsStream, String> {
    match tokio::time::timeout(limit, connect_async(url)).await {
        Ok(Ok((ws, _))) => Ok(ws),
        Ok(Err(e)) => Err(e.to_string()),
        Err(_) => Err(format!("no answer within {} s", limit.as_secs_f32())),
    }
}

/// Keeps an open WebSocket honest: pings it, and notices when it goes quiet.
///
/// A controller that loses power or restarts never closes the socket: the
/// connection is left half-open and a plain read waits for ever, so the state
/// homeCore shows freezes at whatever it was before. So it is pinged every
/// `ping_every`, and nothing at all heard for `silent_after` (pongs count)
/// ends it.
struct Live {
    ping: tokio::time::Interval,
    heard: tokio::time::Instant,
    silent_after: Duration,
}

impl Live {
    fn new(ping_every: Duration, silent_after: Duration) -> Self {
        let start = tokio::time::Instant::now();
        Self {
            ping: tokio::time::interval_at(start + ping_every, ping_every),
            heard: start,
            silent_after,
        }
    }

    /// The next text frame, or why the connection ended: `"closed"` or
    /// `"silent"`.
    async fn next_text<S>(&mut self, ws: &mut S) -> Result<String, &'static str>
    where
        S: futures_util::Stream<Item = Result<Message, tokio_tungstenite::tungstenite::Error>>
            + futures_util::Sink<Message>
            + Unpin,
    {
        loop {
            tokio::select! {
                msg = ws.next() => {
                    self.heard = tokio::time::Instant::now();
                    match msg {
                        Some(Ok(Message::Text(text))) => return Ok(text.to_string()),
                        Some(Ok(Message::Close(_))) | Some(Err(_)) | None => return Err("closed"),
                        _ => {}
                    }
                }
                _ = self.ping.tick() => {
                    if self.heard.elapsed() >= self.silent_after {
                        return Err("silent");
                    }
                    if ws.send(Message::Ping(Vec::new().into())).await.is_err() {
                        return Err("closed");
                    }
                }
            }
        }
    }
}

/// Drive state updates via WLED's WebSocket (`ws://{host}/ws`). Falls back to
/// polling while it can't connect, and reconnects.
async fn run_websocket(rt: Runtime, dev: DeviceConfig, poll_secs: u64) {
    // 0 would reconnect as fast as it can.
    let poll_secs = poll_secs.max(1);
    let client = WledClient::new(&dev.host);
    let url = client.ws_url();
    loop {
        debug!(hc_id = %dev.device_id, url = %url, "Connecting WebSocket");
        match connect_ws(&url, WS_CONNECT_TIMEOUT).await {
            Ok(mut ws) => {
                info!(hc_id = %dev.device_id, url = %url, "WebSocket to WLED {} at {} connected; its state now arrives as it changes", dev.name, dev.host);
                rt.mark(&dev, true).await;
                if let Err(e) = rt
                    .publisher
                    .publish_state_partial(&dev.device_id, &json!({ "connection": "push" }))
                    .await
                {
                    warn!(hc_id = %dev.device_id, error = %e, "Could not tell homeCore that WLED {} ({}) is now on push (WebSocket): {e}. The connection shown may be wrong until it changes again", dev.name, dev.device_id);
                }
                let mut live = Live::new(WS_PING_EVERY, WS_SILENT_AFTER);
                let why = loop {
                    let text = match live.next_text(&mut ws).await {
                        Ok(t) => t,
                        Err(why) => break why,
                    };
                    if let Some((st, info)) = state::from_ws(&text) {
                        let attrs = state::attributes(&st, info.as_ref());
                        if let Err(e) = rt
                            .publisher
                            .publish_state_partial(&dev.device_id, &attrs)
                            .await
                        {
                            warn!(hc_id = %dev.device_id, error = %e, "Could not send WLED {} ({})'s state from its WebSocket to homeCore: {e}. It is sent with its next change", dev.name, dev.device_id);
                        }
                    }
                };
                warn!(hc_id = %dev.device_id, why, "WebSocket to WLED {} at {} lost ({why}). It is polled to see if it is still there (marked offline if not), and reconnected in {poll_secs} s", dev.name, dev.host);
                // Not unavailable yet: a poll says whether it is really gone.
                // Busy (503) is there, just occupied.
                if let Err(e) = client.get_state().await {
                    if !retry::is_busy(&e) {
                        rt.mark(&dev, false).await;
                    }
                }
            }
            Err(e) => {
                debug!(hc_id = %dev.device_id, error = %e, "WebSocket connect failed; polling");
                if let Err(e) = rt
                    .publisher
                    .publish_state_partial(&dev.device_id, &json!({ "connection": "poll" }))
                    .await
                {
                    warn!(hc_id = %dev.device_id, error = %e, "Could not tell homeCore that WLED {} ({}) is now polled: {e}. The connection shown may be wrong until it changes again", dev.name, dev.device_id);
                }
                match client.get_state_info().await {
                    Ok((st, info)) => {
                        if let Err(e) = rt
                            .publisher
                            .publish_state_partial(
                                &dev.device_id,
                                &state::attributes(&st, info.as_ref()),
                            )
                            .await
                        {
                            warn!(hc_id = %dev.device_id, error = %e, "Could not send WLED {} ({})'s polled state to homeCore: {e}. Sent again at the next poll in {poll_secs} s", dev.name, dev.device_id);
                        }
                        rt.mark(&dev, true).await;
                    }
                    Err(_) => {
                        rt.mark(&dev, false).await;
                    }
                }
            }
        }
        tokio::time::sleep(Duration::from_secs(poll_secs)).await;
    }
}

/// Drive state updates via periodic HTTP polling.
async fn run_poller(rt: Runtime, dev: DeviceConfig, poll_secs: u64) {
    let client = WledClient::new(&dev.host);
    // An interval of 0 panics.
    let mut ticker = interval(Duration::from_secs(poll_secs.max(1)));
    // Not assumed: a device startup couldn't reach is marked unavailable, and
    // the first good poll is what puts it back.
    let mut online = false;

    loop {
        ticker.tick().await;
        match client.get_state_info().await {
            Ok((st, info)) => {
                if !online {
                    info!(hc_id = %dev.device_id, host = %dev.host, "WLED {} at {} answered a poll; it is online", dev.name, dev.host);
                    rt.mark(&dev, true).await;
                    online = true;
                }
                let mut attrs = state::attributes(&st, info.as_ref());
                attrs["connection"] = json!("poll");
                if let Err(e) = rt
                    .publisher
                    .publish_state_partial(&dev.device_id, &attrs)
                    .await
                {
                    warn!(hc_id = %dev.device_id, error = %e, "Could not send WLED {} ({})'s polled state to homeCore: {e}. Sent again at the next poll in {} s", dev.name, dev.device_id, poll_secs.max(1));
                }
            }
            Err(e) => {
                if online {
                    warn!(hc_id = %dev.device_id, host = %dev.host, error = %e, "WLED {} at {} stopped answering polls: {e}. Marked offline; polled again every {} s and back online when it answers", dev.name, dev.host, poll_secs.max(1));
                    rt.mark(&dev, false).await;
                    online = false;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    /// A controller at a local address: `serve` gets each accepted socket.
    async fn controller<F, Fut>(serve: F) -> String
    where
        F: FnOnce(tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>) -> Fut
            + Send
            + 'static,
        Fut: std::future::Future<Output = ()> + Send,
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
            serve(ws).await;
        });
        format!("ws://{addr}/ws")
    }

    const PING: Duration = Duration::from_millis(50);
    const SILENT: Duration = Duration::from_millis(200);

    /// A runtime with one controller, at `host`.
    fn one_controller(host: &str) -> (Runtime, DeviceConfig) {
        let mut cfg: crate::config::WledConfig = toml::from_str(&format!(
            "[wled]\ncommand_retry_delay_ms = 10\n[[devices]]\nhost = \"{host}\"\nhc_id = \"20500d54366c\"\nname = \"Porch\"\n"
        ))
        .unwrap();
        cfg.devices[0].device_id = "wled.20500d54366c".into();
        let rt = Runtime::new(
            cfg.clone(),
            "",
            plugin_sdk_rs::DevicePublisher::test_instance("plugin.wled"),
            plugin_sdk_rs::PluginNotices::test_instance(),
        );
        (rt, cfg.devices[0].clone())
    }

    /// Saving a playlist rewrites the whole presets file. When the file
    /// can't be read, it must not be rewritten from nothing: every other
    /// preset on the controller would be gone.
    #[tokio::test]
    async fn a_playlist_is_not_saved_over_presets_that_could_not_be_read() {
        let wled = crate::fake::FakeWled::start().await;
        wled.answer("GET", "/presets.json", 500, "{\"error\":\"busy\"}");
        wled.answer("POST", "/upload", 200, "");
        wled.answer("POST", "/json/state", 200, "{\"success\":true}");
        let (rt, dev) = one_controller(&wled.host);
        let cmd = json!({
            "action": "save_playlist", "name": "Evening",
            "playlist": {"steps": [{"preset_id": 1, "duration_s": 10}]}
        });
        assert!(handle_command(&rt, &dev, &cmd).await.is_err());
        assert!(
            wled.got_at("POST", "/upload").is_empty(),
            "presets.json was rewritten: {:?}",
            wled.got_at("POST", "/upload")
        );
        assert!(wled.got_at("POST", "/json/state").is_empty());
    }

    /// WLED's slots are 1–250; 0 is its scratch slot. A playlist asked for
    /// anywhere else is refused, not written where WLED never lists it.
    #[tokio::test]
    async fn a_playlist_goes_only_in_a_preset_slot() {
        let wled = crate::fake::FakeWled::start().await;
        wled.answer(
            "GET",
            "/presets.json",
            200,
            "{\"0\":{},\"1\":{\"n\":\"One\"}}",
        );
        wled.answer("POST", "/upload", 200, "");
        let (rt, dev) = one_controller(&wled.host);
        for slot in [0, 251] {
            let cmd = json!({
                "action": "save_playlist", "slot": slot, "name": "Evening",
                "playlist": {"steps": [{"preset_id": 1}]}
            });
            let e = handle_command(&rt, &dev, &cmd).await.unwrap_err();
            assert!(e.to_string().contains("1–250"), "{e}");
        }
        assert!(wled.got_at("POST", "/upload").is_empty());
        // A slot that is one is written, the rest of the file kept.
        let cmd = json!({
            "action": "save_playlist", "slot": 7, "name": "Evening",
            "playlist": {"steps": [{"preset_id": 1}]}
        });
        handle_command(&rt, &dev, &cmd).await.unwrap();
        let up = wled.got_at("POST", "/upload");
        assert_eq!(up.len(), 1);
        assert!(up[0].text().contains("\"One\"") && up[0].text().contains("Evening"));
    }

    /// A command WLED can't be sent as asked fails, saying why, and nothing
    /// of it is sent: the rule run that sent it learns now, not after
    /// waiting for a confirmation that never comes.
    #[tokio::test]
    async fn a_command_with_a_value_it_cant_take_is_refused_and_says_why() {
        let wled = crate::fake::FakeWled::start().await;
        wled.answer("POST", "/json/state", 200, "{\"success\":true}");
        let (rt, dev) = one_controller(&wled.host);
        for (cmd, word) in [
            (json!({"brightness_pct": "bright"}), "brightness_pct"),
            (
                json!({"on": true, "brightness_pct": "bright"}),
                "brightness_pct",
            ),
            (json!({"on": "yes"}), "on"),
            (json!({"color_rgb": "red"}), "color_rgb"),
            (json!({"segment": "front", "effect_id": 2}), "segment"),
            (json!({"effect_id": -3}), "effect_id"),
            (json!({"nothing": 1}), "nothing"),
        ] {
            let e = handle_command(&rt, &dev, &cmd).await.unwrap_err();
            assert!(e.to_string().contains(word), "{cmd}: {e}");
            assert_eq!(error_code(&e), "invalid_params", "{cmd}");
        }
        assert!(wled.got_at("POST", "/json/state").is_empty());
        // What it does take still goes.
        for cmd in [
            json!({"on": "toggle"}),
            json!({"brightness_pct": "50"}),
            json!({"segment": "1", "effect_id": 2}),
        ] {
            handle_command(&rt, &dev, &cmd).await.unwrap();
        }
        assert_eq!(wled.got_at("POST", "/json/state").len(), 3);
    }

    /// `power_on_preset_id` and `power_on` are published as writable: a write
    /// of either changes the controller's power-on settings, only what was
    /// written.
    #[tokio::test]
    async fn the_power_on_settings_are_written_by_their_names() {
        let wled = crate::fake::FakeWled::start().await;
        wled.answer("POST", "/json/cfg", 200, "{\"success\":true}");
        wled.answer("POST", "/json/state", 200, "{\"success\":true}");
        let (rt, dev) = one_controller(&wled.host);
        let hc = json!({"_hc": {"change": {"source": "rule"}}});
        let mut cmd = hc.clone();
        cmd["power_on_preset_id"] = json!(14);
        handle_command(&rt, &dev, &cmd).await.unwrap();
        let mut cmd = hc.clone();
        cmd["power_on"] = json!(false);
        cmd["brightness_pct"] = json!(50);
        handle_command(&rt, &dev, &cmd).await.unwrap();
        let sent: Vec<Value> = wled
            .got_at("POST", "/json/cfg")
            .iter()
            .map(|r| serde_json::from_slice(&r.body).unwrap())
            .collect();
        assert_eq!(
            sent,
            [json!({"def": {"ps": 14}}), json!({"def": {"on": false}})]
        );
        // The rest of a command is still sent.
        let state = wled.got_at("POST", "/json/state");
        assert_eq!(state.len(), 1);
        assert!(
            state[0].text().contains("\"bri\":128"),
            "{}",
            state[0].text()
        );
        let e = handle_command(&rt, &dev, &json!({"power_on_preset_id": "x"}))
            .await
            .unwrap_err();
        assert_eq!(error_code(&e), "invalid_params");
    }

    /// A poll interval of 0 (the per-controller override takes any number,
    /// and `update_device` writes what it is given) neither panics nor spins.
    #[tokio::test]
    async fn a_poll_interval_of_zero_is_taken_as_one_second() {
        let wled = crate::fake::FakeWled::start().await;
        wled.answer("GET", "/json/si", 500, "{}");
        let (rt, dev) = one_controller(&wled.host);
        let poller = tokio::spawn(run_poller(rt.clone(), dev.clone(), 0));
        let ws = tokio::spawn(run_websocket(rt, dev, 0));
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(
            !poller.is_finished(),
            "the poller stopped: {:?}",
            poller.await
        );
        assert!(!ws.is_finished(), "the WebSocket loop stopped");
        ws.abort();
        poller.abort();
        // Once a second at most, not as fast as it can.
        let asked = wled.got_at("GET", "/json/si").len();
        assert!(asked <= 2, "asked {asked} times in 300 ms");
    }

    /// A command that worked with no state published for it (a restart, a
    /// setting, an install begun, a rename) is said to have worked: once
    /// this plugin has sent any `cmd/result`, core waits for one or the
    /// other for every command, and would call these timed out.
    #[tokio::test]
    async fn a_command_that_worked_unseen_is_said_to_have() {
        let wled = crate::fake::FakeWled::start().await;
        wled.answer("POST", "/json/state", 200, "{\"success\":true}");
        wled.answer("POST", "/json/cfg", 200, "{\"success\":true}");
        wled.answer(
            "GET",
            "/presets.json",
            200,
            "{\"0\":{},\"3\":{\"n\":\"Three\"}}",
        );
        wled.answer("POST", "/upload", 200, "");
        let (rt, dev) = one_controller(&wled.host);
        for cmd in [
            json!({"action": "restart"}),
            json!({"action": "set_power_on_preset", "preset_id": 3}),
            json!({"action": "rename_preset", "preset_id": 3, "name": "Drei"}),
            // Its state can't be read back (the fake has no /json/si).
            json!({"on": true}),
        ] {
            assert_eq!(
                handle_command(&rt, &dev, &cmd).await.unwrap(),
                Done::Unsaid,
                "{cmd}"
            );
        }
    }

    /// A controller that turns a command down fails it, as one not there.
    #[tokio::test]
    async fn a_command_the_controller_turns_down_fails() {
        let wled = crate::fake::FakeWled::start().await;
        wled.answer("POST", "/json/state", 400, "{\"error\":9}");
        let (rt, dev) = one_controller(&wled.host);
        let e = handle_command(&rt, &dev, &json!({"on": true}))
            .await
            .unwrap_err();
        assert_eq!(error_code(&e), "rejected", "{e}");
        let gone = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap().to_string()
        };
        let (rt, dev) = one_controller(&gone);
        let e = handle_command(&rt, &dev, &json!({"on": true}))
            .await
            .unwrap_err();
        assert_eq!(error_code(&e), "unreachable", "{e}");
    }

    /// The house's front controller, 2026-12-23: it took the sunset command's
    /// connection and closed it unanswered, and the lights stayed off. A
    /// command that meets that is sent again, as often as the settings say.
    #[tokio::test]
    async fn a_command_the_controller_drops_is_sent_again() {
        let wled = crate::fake::FakeWled::start().await;
        wled.answer("POST", "/json/state", 200, "{\"success\":true}");
        wled.drop_next("POST", "/json/state", 2);
        let (rt, dev) = one_controller(&wled.host);
        handle_command(&rt, &dev, &json!({"on": true, "preset_id": 4}))
            .await
            .expect("sent on the third try");
        let sent = wled.got_at("POST", "/json/state");
        assert_eq!(sent.len(), 3);
        assert!(sent.iter().all(|r| r.text() == sent[0].text()));

        // More drops than retries: it fails, and says how often it tried.
        wled.drop_next("POST", "/json/state", 4);
        let e = handle_command(&rt, &dev, &json!({"on": true}))
            .await
            .unwrap_err();
        assert!(format!("{e:#}").contains("4 times"), "{e:#}");
        assert_eq!(error_code(&e), "unreachable", "{e:#}");
        assert_eq!(wled.got_at("POST", "/json/state").len(), 3 + 4);
    }

    /// Busy (503, WLED's `{"error":3}`) is tried again; turned down (400) is
    /// not: that answer wouldn't change.
    #[tokio::test]
    async fn busy_is_tried_again_and_turned_down_is_not() {
        let wled = crate::fake::FakeWled::start().await;
        wled.answer("POST", "/json/state", 200, "{\"success\":true}");
        wled.fail_next("POST", "/json/state", 1, 503);
        let (rt, dev) = one_controller(&wled.host);
        handle_command(&rt, &dev, &json!({"on": true}))
            .await
            .unwrap();
        assert_eq!(wled.got_at("POST", "/json/state").len(), 2);

        wled.fail_next("POST", "/json/state", 1, 400);
        let e = handle_command(&rt, &dev, &json!({"on": true}))
            .await
            .unwrap_err();
        assert_eq!(error_code(&e), "rejected", "{e:#}");
        assert_eq!(wled.got_at("POST", "/json/state").len(), 3);
    }

    /// A toggle whose answer was lost may have been applied: sent again it
    /// could flip the lights back. It fails instead of guessing.
    #[tokio::test]
    async fn a_dropped_toggle_is_not_sent_twice() {
        let wled = crate::fake::FakeWled::start().await;
        wled.answer("POST", "/json/state", 200, "{\"success\":true}");
        wled.drop_next("POST", "/json/state", 1);
        let (rt, dev) = one_controller(&wled.host);
        assert!(handle_command(&rt, &dev, &json!({"on": "toggle"}))
            .await
            .is_err());
        assert_eq!(wled.got_at("POST", "/json/state").len(), 1);
    }

    /// `command_retries = 0` sends each command once.
    #[tokio::test]
    async fn no_retries_sends_once() {
        let wled = crate::fake::FakeWled::start().await;
        wled.answer("POST", "/json/state", 200, "{\"success\":true}");
        wled.drop_next("POST", "/json/state", 1);
        let (mut rt, dev) = one_controller(&wled.host);
        rt.cfg.wled.command_retries = 0;
        assert!(handle_command(&rt, &dev, &json!({"on": true}))
            .await
            .is_err());
        assert_eq!(wled.got_at("POST", "/json/state").len(), 1);
    }

    /// Commands to one controller go in the order they came, even when the
    /// first is being tried again: an "on" retried after the "off" that
    /// followed it would leave the lights on.
    #[tokio::test]
    async fn a_retried_command_does_not_land_after_a_later_one() {
        let wled = crate::fake::FakeWled::start().await;
        wled.answer("POST", "/json/state", 200, "{\"success\":true}");
        wled.drop_next("POST", "/json/state", 2);
        let (rt, dev) = one_controller(&wled.host);
        let (tx, rx) = mpsc::unbounded_channel();
        let queue = tokio::spawn(run_queue(rt, dev, rx));
        for on in [true, false] {
            tx.send(Queued {
                cmd: json!({ "on": on }),
                came: tokio::time::Instant::now(),
            })
            .unwrap();
        }
        drop(tx);
        tokio::time::timeout(Duration::from_secs(5), queue)
            .await
            .expect("the queue finished")
            .unwrap();
        let bodies: Vec<Value> = wled
            .got_at("POST", "/json/state")
            .iter()
            .map(|r| serde_json::from_slice::<Value>(&r.body).unwrap()["on"].clone())
            .collect();
        assert_eq!(
            bodies,
            [json!(true), json!(true), json!(true), json!(false)]
        );
    }

    /// A command that waited past its deadline behind others the controller
    /// didn't answer is not sent: played late, it would undo what came after.
    #[tokio::test]
    async fn a_command_that_waited_too_long_is_not_sent() {
        let wled = crate::fake::FakeWled::start().await;
        wled.answer("POST", "/json/state", 200, "{\"success\":true}");
        let (rt, dev) = one_controller(&wled.host);
        let (tx, rx) = mpsc::unbounded_channel();
        let queue = tokio::spawn(run_queue(rt, dev, rx));
        let now = tokio::time::Instant::now();
        tx.send(Queued {
            cmd: json!({"on": true}),
            came: now - retry::COMMAND_DEADLINE - Duration::from_secs(1),
        })
        .unwrap();
        tx.send(Queued {
            cmd: json!({"on": false}),
            came: now,
        })
        .unwrap();
        drop(tx);
        queue.await.unwrap();
        let sent = wled.got_at("POST", "/json/state");
        assert_eq!(sent.len(), 1);
        assert!(sent[0].text().contains("false"), "{}", sent[0].text());
    }

    /// No retry starts past the command's deadline, however many are left.
    #[tokio::test]
    async fn retries_stop_at_the_deadline() {
        let wled = crate::fake::FakeWled::start().await;
        wled.answer("POST", "/json/state", 200, "{\"success\":true}");
        wled.drop_next("POST", "/json/state", 5);
        let (mut rt, dev) = one_controller(&wled.host);
        rt.cfg.wled.command_retries = 5;
        rt.cfg.wled.command_retry_delay_ms = 300;
        let until = tokio::time::Instant::now() + Duration::from_millis(500);
        let e = handle_command_until(&rt, &dev, &json!({"on": true}), until)
            .await
            .unwrap_err();
        assert!(format!("{e:#}").contains("gave up after 1 of 5"), "{e:#}");
        assert_eq!(wled.got_at("POST", "/json/state").len(), 2);
    }

    /// Busy while its presets are read (503): read again, then saved.
    #[tokio::test]
    async fn busy_reading_presets_is_tried_again() {
        let wled = crate::fake::FakeWled::start().await;
        wled.answer("GET", "/presets.json", 200, "{\"0\":{}}");
        wled.fail_next("GET", "/presets.json", 1, 503);
        wled.answer("POST", "/upload", 200, "");
        let (rt, dev) = one_controller(&wled.host);
        let cmd = json!({
            "action": "save_playlist", "slot": 2, "name": "Evening",
            "playlist": {"steps": [{"preset_id": 1}]}
        });
        handle_command(&rt, &dev, &cmd).await.unwrap();
        assert_eq!(wled.got_at("GET", "/presets.json").len(), 2);
        assert_eq!(wled.got_at("POST", "/upload").len(), 1);
    }

    /// Busy is there: a controller that answers 503 when its WebSocket drops
    /// is not taken for gone.
    #[tokio::test]
    async fn busy_is_reachable() {
        let wled = crate::fake::FakeWled::start().await;
        wled.fail_next("GET", "/json/state", 1, 503);
        let e = WledClient::new(&wled.host).get_state().await.unwrap_err();
        assert!(retry::is_busy(&e), "{e:#}");
        let gone = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap().to_string()
        };
        let e = WledClient::new(&gone).get_state().await.unwrap_err();
        assert!(!retry::is_busy(&e), "{e:#}");
    }

    #[tokio::test]
    async fn a_controller_that_never_answers_the_upgrade_is_given_up_on() {
        // Takes the TCP connection, then says nothing at all.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (_tcp, _) = listener.accept().await.unwrap();
            tokio::time::sleep(Duration::from_secs(30)).await;
        });
        let url = format!("ws://{addr}/ws");
        let got = tokio::time::timeout(
            Duration::from_secs(5),
            connect_ws(&url, Duration::from_millis(200)),
        )
        .await
        .expect("connecting must give up by itself");
        let Err(e) = got else {
            panic!("not connected");
        };
        assert!(e.contains("no answer"), "{e}");
    }

    #[tokio::test]
    async fn a_controller_that_goes_quiet_without_closing_is_given_up_on() {
        // Like a controller that lost power: one state, then nothing, and the
        // socket never closed. It never reads, so it never answers a ping.
        let url = controller(|mut ws| async move {
            ws.send(Message::Text("{\"state\":{\"on\":true}}".into()))
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_secs(30)).await;
            drop(ws);
        })
        .await;
        let (mut ws, _) = connect_async(&url).await.unwrap();
        let mut got = Vec::new();
        let why = tokio::time::timeout(Duration::from_secs(5), async {
            let mut live = Live::new(PING, SILENT);
            loop {
                match live.next_text(&mut ws).await {
                    Ok(t) => got.push(t),
                    Err(why) => break why,
                }
            }
        })
        .await
        .expect("it should give up on a silent controller");
        assert_eq!(why, "silent");
        assert_eq!(got.len(), 1, "the state it did send is still read");
    }

    #[tokio::test]
    async fn a_controller_that_answers_pings_stays_connected() {
        // Reading is what answers a ping with a pong.
        let url = controller(|mut ws| async move { while ws.next().await.is_some() {} }).await;
        let (mut ws, _) = connect_async(&url).await.unwrap();
        let ran = tokio::time::timeout(SILENT * 4, async {
            let mut live = Live::new(PING, SILENT);
            while live.next_text(&mut ws).await.is_ok() {}
            live.next_text(&mut ws).await.unwrap_err()
        })
        .await;
        assert!(ran.is_err(), "still connected, got {ran:?}");
    }

    #[tokio::test]
    async fn a_controller_that_closes_is_seen_closing() {
        let url = controller(|mut ws| async move {
            let _ = ws.close(None).await;
        })
        .await;
        let (mut ws, _) = connect_async(&url).await.unwrap();
        let why = tokio::time::timeout(Duration::from_secs(5), async {
            let mut live = Live::new(PING, SILENT);
            while live.next_text(&mut ws).await.is_ok() {}
            live.next_text(&mut ws).await.unwrap_err()
        })
        .await
        .unwrap();
        assert_eq!(why, "closed");
    }
}
