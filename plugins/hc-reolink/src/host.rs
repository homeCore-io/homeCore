//! One address — a camera on its own, an NVR or a Home Hub — kept signed in,
//! its cameras registered, and watched.
//!
//! On (re)connecting it reads what the address is, its channels, and what
//! each camera can do; registers each camera with its spotlight and siren;
//! adds their streams to go2rtc; then asks every `poll_secs` what they see
//! (one request for all of an NVR's cameras). A detection that starts gets a
//! snapshot; a doorbell press is published as a button press. When the
//! address stops answering, its cameras go offline and an alert says so; it
//! is tried again with a growing wait.

use crate::api::{self, Detections, Features, Reolink};
use crate::camera;
use crate::config::{HostEntry, ReolinkSection};
use crate::go2rtc::Go2rtc;
use anyhow::{anyhow, Result};
use plugin_sdk_rs::types::PluginAlert;
use plugin_sdk_rs::{DeviceHardware, DevicePublisher};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tracing::{info, warn};

/// How long a camera behind an NVR takes to show a spotlight change: read
/// sooner, and the NVR answers with the state from before it.
const LED_SETTLES: Duration = Duration::from_secs(2);

/// A snapshot at most this often per camera.
const SNAP_EVERY: Duration = Duration::from_secs(10);

/// What a device id is: which address, which channel, which part of it.
#[derive(Clone)]
pub struct Target {
    pub host: Arc<Host>,
    pub channel: u32,
    pub camera: String,
    pub kind: Kind,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Camera,
    Spotlight,
    Siren,
}

/// What the plugin shares between its addresses and its command loop.
pub struct Ctx {
    /// Each siren sounding, and its end.
    pub sirens: Arc<crate::siren::Sirens>,
    pub publisher: DevicePublisher,
    pub cfg: ReolinkSection,
    pub files_dir: PathBuf,
    pub go2rtc: Option<Go2rtc>,
    pub targets: Mutex<HashMap<String, Target>>,
    /// The plugin's alerts now, by topic and key.
    pub alerts: Mutex<HashMap<(String, String), PluginAlert>>,
    /// Each address's last word, for the status action.
    pub status: Mutex<HashMap<String, Value>>,
    /// How many addresses are configured, and each one's devices once it has answered.
    pub hosts: usize,
    pub live: Mutex<HashMap<String, std::collections::HashSet<String>>>,
}

impl Ctx {
    pub async fn alert(&self, topic: &str, key: &str, reason: Option<String>) {
        let list: Vec<PluginAlert> = {
            let mut a = self.alerts.lock().expect("alerts");
            let k = (topic.to_string(), key.to_string());
            let changed = match &reason {
                Some(r) => {
                    // Every role reads alerts: no token or password, whatever the error said.
                    let mut al = PluginAlert::new(topic, crate::redact::redact(r));
                    al.key = Some(key.to_string());
                    a.insert(k, al.clone()) != Some(al)
                }
                None => a.remove(&k).is_some(),
            };
            if !changed {
                return;
            }
            a.values().cloned().collect()
        };
        if let Err(e) = self.publisher.set_plugin_alerts(&list).await {
            let why = crate::redact::redact(&e.to_string());
            warn!(topic, key, error = %why, "Could not send the plugin's alerts to homeCore after the {topic} alert for {key} changed: {why}. homeCore's list stays out of date until the next alert change");
        }
    }

    /// An address answered with these devices. Once every address has, what
    /// homeCore holds that none of them has (a camera taken off an NVR, an
    /// NVR's empty slots) is retired; never sooner, or a camera behind an
    /// address that hadn't answered yet would go too.
    pub async fn answered(&self, host: &str, devices: std::collections::HashSet<String>) {
        let all = {
            let mut live = self.live.lock().expect("live");
            live.insert(host.to_string(), devices);
            (live.len() >= self.hosts).then(|| live.values().flatten().cloned().collect())
        };
        if let Some(all) = all {
            match self.publisher.reconcile_devices(all).await {
                Ok(r) => {
                    for id in &r.stale_unregistered {
                        info!(device_id = %id, "Removed {id} from homeCore: none of the configured cameras and NVRs has it any more (taken off an NVR, or an empty slot)");
                    }
                }
                Err(e) => {
                    let why = crate::redact::redact(&e.to_string());
                    warn!(error = %why, "Could not remove the camera devices no configured camera or NVR has any more: {why}. Tried again the next time a device reconnects")
                }
            }
        }
    }

    fn set_status(&self, host: &str, v: Value) {
        self.status
            .lock()
            .expect("status")
            .insert(host.to_string(), v);
    }
}

/// A camera as the plugin keeps it.
#[derive(Clone, Debug)]
pub struct Cam {
    /// Its device id: the instance and its local id.
    pub id: String,
    /// Its local id: its serial, or its NVR's serial and its uid.
    pub local: String,
    /// Its spotlight's and siren's device ids (used only if it has them).
    pub spotlight: String,
    pub siren: String,
    pub channel: u32,
    pub name: String,
    pub model: String,
    /// Its own firmware, when the camera itself said it. A camera behind an
    /// NVR or Hub has none here: the recorder's is not the camera's.
    pub firmware: String,
    pub online: bool,
    pub features: Features,
    pub presets: Vec<(u32, String)>,
    pub seen: Detections,
    pub last_snap: Option<Instant>,
}

impl Cam {
    /// Its devices in homeCore: itself, and a spotlight and siren only if it
    /// has them. Marking one it hasn't would make an empty device of it.
    pub fn device_ids(&self) -> Vec<String> {
        let mut ids = vec![self.id.clone()];
        if self.features.spotlight {
            ids.push(self.spotlight.clone());
        }
        if self.features.siren {
            ids.push(self.siren.clone());
        }
        ids
    }
}

pub struct Host {
    pub entry: HostEntry,
    pub api: Reolink,
    /// Events are arriving by push now: asking can be rare.
    pub pushing: std::sync::atomic::AtomicBool,
    pub cams: tokio::sync::Mutex<Vec<Cam>>,
    pub hub: Mutex<bool>,
    /// Each spotlight as last published, by channel.
    pub lights: Mutex<std::collections::HashMap<u32, Light>>,
}

/// A spotlight as homeCore was last told.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Light {
    pub on: bool,
    pub bright: u8,
    /// When push last said, which a read then doesn't overrule for a while.
    pub pushed: Option<Instant>,
}

/// After a push about a spotlight, a read doesn't contradict it for this
/// long: some firmware reads only the light's own setting, not a light the
/// camera turned on itself.
const PUSH_WINS: Duration = Duration::from_secs(120);

impl Host {
    pub fn new(entry: HostEntry) -> Result<Arc<Self>> {
        let api = Reolink::new(
            &entry.address,
            entry.https,
            &entry.username,
            &entry.password,
        )?;
        Ok(Arc::new(Self {
            entry,
            api,
            pushing: std::sync::atomic::AtomicBool::new(false),
            cams: tokio::sync::Mutex::new(Vec::new()),
            hub: Mutex::new(false),
            lights: Mutex::new(std::collections::HashMap::new()),
        }))
    }

    fn label(&self) -> &str {
        if self.entry.name.is_empty() {
            &self.entry.id
        } else {
            &self.entry.name
        }
    }
}

/// After a refused sign-in, this long before the next: Reolink locks an
/// account for a while after five refusals, and a quick retry would lock it,
/// for everything else that signs in with it too.
pub const AFTER_REFUSAL: Duration = Duration::from_secs(600);

/// Keep one address signed in and watched, for as long as the plugin runs.
pub async fn run(ctx: Arc<Ctx>, host: Arc<Host>) {
    if ctx.cfg.push {
        tokio::spawn(push_loop(ctx.clone(), host.clone()));
    }
    let mut wait = Duration::from_secs(5);
    loop {
        match connect(&ctx, &host).await {
            Ok(()) => {
                ctx.alert("host_unreachable", &host.entry.id, None).await;
                ctx.alert("no_serial", &host.entry.id, None).await;
                ctx.alert("login_refused", &host.entry.id, None).await;
                wait = Duration::from_secs(5);
                if let Err(e) = watch(&ctx, &host).await {
                    let why = crate::redact::redact(&e.to_string());
                    warn!(host = %host.entry.id, error = %why, "Reolink {} stopped answering while being read: {why}. Its cameras are marked offline; connecting again in {} s", host.entry.id, wait.as_secs());
                    went_offline(&ctx, &host, &e).await;
                }
            }
            Err(e) => {
                let why = crate::redact::redact(&e.to_string());
                let next = if e.downcast_ref::<api::LoginRefused>().is_some() {
                    AFTER_REFUSAL
                } else {
                    wait
                };
                warn!(host = %host.entry.id, error = %why, "Could not connect to Reolink {}: {why}. Its cameras are marked offline; trying again in {} s", host.entry.id, next.as_secs());
                went_offline(&ctx, &host, &e).await;
                if e.downcast_ref::<api::LoginRefused>().is_some() {
                    // A refusal isn't fixed by trying again: wait for a new password.
                    tokio::time::sleep(AFTER_REFUSAL).await;
                    continue;
                }
            }
        }
        tokio::time::sleep(wait).await;
        wait = (wait * 2).min(Duration::from_secs(120));
    }
}

async fn went_offline(ctx: &Ctx, host: &Host, e: &anyhow::Error) {
    let refused = e.downcast_ref::<api::LoginRefused>().is_some();
    let no_serial = e.downcast_ref::<api::NoSerial>().is_some();
    let (topic, reason) = if no_serial {
        (
            "no_serial",
            format!(
                "{} didn't report its serial number, which its cameras' device ids are made from; they're added once it does.",
                host.label()
            ),
        )
    } else if refused {
        (
            "login_refused",
            format!(
                "{} refused the sign-in: check the user name and password. Trying again in 10 minutes, or when the settings change.",
                host.label()
            ),
        )
    } else {
        (
            "host_unreachable",
            format!("{} isn't answering.", host.label()),
        )
    };
    ctx.alert(topic, &host.entry.id, Some(reason.clone())).await;
    ctx.set_status(&host.entry.id, json!({ "ok": false, "why": reason }));
    for c in host.cams.lock().await.iter() {
        for id in c.device_ids() {
            if let Err(e) = ctx.publisher.set_available(&id, false).await {
                warn!(device = %id, error = %e, "Reolink {} is not answering, but marking its camera {id} offline in homeCore failed: {e}. Tried again the next time it goes offline", host.entry.id);
            }
        }
    }
}

/// Find out what the address is and what its cameras can do, and register them.
async fn connect(ctx: &Ctx, host: &Arc<Host>) -> Result<()> {
    let e = &host.entry;
    let dev = api::parse_dev_info(&host.api.one(api::cmd("GetDevInfo", json!({}))).await?);
    // Its cameras' ids are made from its serial: none, no cameras yet.
    if camera::usable_serial(&dev.serial).is_none() {
        return Err(anyhow::Error::new(api::NoSerial));
    }
    let own_name = if e.name.is_empty() {
        dev.name.clone()
    } else {
        e.name.clone()
    };
    let channels: Vec<api::ChannelInfo> = if dev.hub {
        api::parse_channels(
            &host
                .api
                .one(api::cmd("GetChannelstatus", json!({})))
                .await?,
        )
    } else {
        // A camera on its own is one camera, whatever channelNum says: a Duo
        // joins its lenses into one picture on channel 0.
        vec![api::ChannelInfo {
            channel: 0,
            name: own_name.clone(),
            online: true,
            model: dev.model.clone(),
            uid: String::new(),
        }]
    };
    let channels: Vec<api::ChannelInfo> = channels.into_iter().filter(|c| !c.empty()).collect();
    // Only an NVR or Hub is asked again which cameras it has.
    *host.hub.lock().expect("hub") = dev.hub;
    let ability = host
        .api
        .one(api::cmd(
            "GetAbility",
            json!({ "User": { "userName": e.username } }),
        ))
        .await
        .unwrap_or_else(|err| {
            // Its cameras are still added, but without what this would have
            // shown: spotlight, siren, PTZ. Until the next connect.
            warn!(host = %e.id, error = %crate::redact::redact(&err.to_string()), "Could not read what the cameras of Reolink {} can do: {}. They are added without spotlight, siren and PTZ until it next connects", e.id, crate::redact::redact(&err.to_string()));
            Value::Null
        });

    // What each channel was this run, for a camera whose uid the NVR leaves
    // out now (it does, for one that is off).
    let before: HashMap<u32, String> = host
        .cams
        .lock()
        .await
        .iter()
        .map(|c| (c.channel, c.local.clone()))
        .collect();
    let mut cams = Vec::new();
    let mut unnamed = Vec::new();
    for ch in channels {
        let local = camera::camera_local(&dev.serial, dev.hub.then_some(ch.uid.as_str()))
            .or_else(|| before.get(&ch.channel).cloned());
        let ids = local.as_deref().and_then(|l| device_ids(&ctx.publisher, l));
        let (Some(local), Some((id, spotlight, siren))) = (local, ids) else {
            // An NVR's camera with no uid yet (off since the plugin started):
            // registered once the NVR says it.
            warn!(host = %e.id, channel = ch.channel + 1, name = %ch.name, "Camera {} ({}) on Reolink {} has no uid yet (off since the plugin started), so it has no device id; it is added once the NVR reports one", ch.channel + 1, ch.name, e.id);
            unnamed.push(ch.channel);
            continue;
        };
        let mut f = api::parse_abilities(&api::ability_for(&ability, ch.channel));
        let (seen, sees) = read_events(host, ch.channel).await.unwrap_or_else(|err| {
            warn!(host = %e.id, channel = ch.channel + 1, error = %crate::redact::redact(&err.to_string()), "Could not read what camera {} on Reolink {} detects: {}. It is added with motion only until the device next connects", ch.channel + 1, e.id, crate::redact::redact(&err.to_string()));
            Default::default()
        });
        f.person = sees.person;
        f.vehicle = sees.vehicle;
        f.animal = sees.animal;
        f.package = sees.package;
        f.doorbell = sees.doorbell || ch.model.to_lowercase().contains("doorbell");
        let presets = if f.ptz {
            host.api
                .one(api::cmd("GetPtzPreset", json!({ "channel": ch.channel })))
                .await
                .map(|v| api::parse_presets(&v))
                .unwrap_or_else(|err| {
                    warn!(host = %e.id, channel = ch.channel + 1, error = %crate::redact::redact(&err.to_string()), "Could not read the PTZ presets of camera {} on Reolink {}: {}. It is added with none until the device next connects", ch.channel + 1, e.id, crate::redact::redact(&err.to_string()));
                    Vec::new()
                })
        } else {
            Vec::new()
        };
        let name = if ch.name.is_empty() {
            format!("{} {}", host.label(), ch.channel + 1)
        } else {
            ch.name.clone()
        };
        // An NVR's list leaves out each camera's model: ask.
        let model = if !ch.model.is_empty() {
            ch.model.clone()
        } else if dev.hub {
            host.api
                .one(api::cmd("GetChnTypeInfo", json!({ "channel": ch.channel })))
                .await
                .map(|v| api::parse_type_info(&v))
                .unwrap_or_else(|err| {
                    warn!(host = %e.id, channel = ch.channel + 1, error = %crate::redact::redact(&err.to_string()), "Could not read the model of camera {} on Reolink {}: {}. It is added without one until the device next connects", ch.channel + 1, e.id, crate::redact::redact(&err.to_string()));
                    String::new()
                })
        } else {
            dev.model.clone()
        };
        cams.push(Cam {
            id,
            local,
            spotlight,
            siren,
            channel: ch.channel,
            name,
            model,
            firmware: if dev.hub {
                String::new()
            } else {
                dev.firmware.clone()
            },
            online: ch.online,
            features: f,
            presets,
            seen,
            last_snap: None,
        });
    }

    for c in &cams {
        register(ctx, host, c).await?;
    }
    info!(host = %e.id, model = %dev.model, cameras = cams.len(), "Reolink {} ({}) answered; {} camera(s) registered", e.id, dev.model, cams.len());
    ctx.set_status(
        &e.id,
        json!({ "ok": true, "model": dev.model, "firmware": dev.firmware, "hub": dev.hub,
                "cameras": cams.iter().map(|c| json!({ "id": c.id, "name": c.name, "channel": c.channel + 1, "online": c.online })).collect::<Vec<_>>() }),
    );
    // A camera has more than this account may use: say so, once, by address.
    let denied: Vec<&str> = {
        let mut d: Vec<&str> = cams
            .iter()
            .flat_map(|c| c.features.denied.iter().copied())
            .collect();
        d.sort();
        d.dedup();
        d
    };
    ctx.alert(
        "account_limited",
        &e.id,
        (!denied.is_empty()).then(|| {
            format!(
                "{} is signed in as {}, who may not use {}. Sign in with an account that may, to control them here.",
                host.label(),
                e.username,
                list(&denied)
            )
        }),
    )
    .await;
    let live: std::collections::HashSet<String> = cams.iter().flat_map(Cam::device_ids).collect();
    *host.cams.lock().await = cams;
    // A camera not added yet still has its device in homeCore (under an
    // id this run doesn't know): nothing is retired until it is placed.
    if unnamed.is_empty() {
        ctx.answered(&e.id, live).await;
    } else {
        info!(host = %e.id, channels = ?unnamed, "Not removing any old camera devices while cameras on channels {} of Reolink {} have no id yet: one may be among them", unnamed.iter().map(|c| (c + 1).to_string()).collect::<Vec<_>>().join(", "), e.id);
    }
    Ok(())
}

/// What a channel sees, and what it can detect: `GetEvents`, else the older pair.
async fn read_events(host: &Host, channel: u32) -> Result<(Detections, Features)> {
    match host
        .api
        .one(api::cmd("GetEvents", json!({ "channel": channel })))
        .await
    {
        Ok(v) => Ok(api::parse_events(&v)),
        Err(_) => {
            let r = host
                .api
                .call(&[
                    api::cmd("GetMdState", json!({ "channel": channel })),
                    api::cmd("GetAiState", json!({ "channel": channel })),
                ])
                .await?;
            let md = r
                .first()
                .and_then(|x| x.as_ref().ok())
                .cloned()
                .unwrap_or_default();
            let ai = r
                .get(1)
                .and_then(|x| x.as_ref().ok())
                .cloned()
                .unwrap_or_default();
            Ok(api::parse_md_ai(&md, &ai))
        }
    }
}

/// What a camera's spotlight or siren says of itself: who makes it, and that
/// it is part of that camera, so the app's lists can keep it with the camera.
fn part_hardware(c: &Cam) -> DeviceHardware {
    DeviceHardware::new().manufacturer("Reolink").behind(&c.id)
}

async fn register(ctx: &Ctx, host: &Arc<Host>, c: &Cam) -> Result<()> {
    let p = &ctx.publisher;
    // Who makes it, which one it is and its firmware, for the app's device
    // lists: only what the camera said.
    let mut hw = DeviceHardware::new().manufacturer("Reolink");
    if !c.model.trim().is_empty() {
        hw = hw.model(c.model.trim());
    }
    if !c.firmware.trim().is_empty() {
        hw = hw.sw_version(c.firmware.trim());
    }
    p.register_device_detailed(&c.id, &c.name, Some("camera"), None, None, Some(&hw))
        .await?;
    p.register_device_schema_json(&c.id, &camera::camera_schema(&c.features, &c.presets))
        .await?;
    p.subscribe_commands(&c.id).await?;
    let mut state = camera::detections_state(&c.seen, &c.features);
    state["model"] = json!(c.model);
    if let Some(g) = &ctx.go2rtc {
        let (sub, hd) = if ctx.cfg.go2rtc.add_streams {
            let (s, h) = camera::stream_names(&c.local);
            (Some(s), Some(h))
        } else {
            // Names someone set up in go2rtc, by the camera's place in the list.
            let named = |l: &Vec<String>| {
                l.get(c.channel as usize)
                    .filter(|n| !n.trim().is_empty())
                    .map(|n| n.trim().to_string())
            };
            (named(&host.entry.streams), named(&host.entry.streams_hd))
        };
        state["stream"] = json!(sub);
        state["stream_hd"] = json!(hd);
        if ctx.cfg.go2rtc.add_streams {
            let ok = put_streams(g, host, c).await;
            ctx.alert(
                "go2rtc_unreachable",
                "",
                ok.as_ref()
                    .err()
                    .map(|e| format!("go2rtc didn't take the cameras' streams: {e}")),
            )
            .await;
        }
    }
    if c.features.doorbell {
        state["pushed"] = Value::Null;
    }
    // Its newest still from before a restart, so its card isn't blank until it sees something.
    let snaps = ctx.files_dir.join("snap");
    if let Some((rel, ms)) = newest_snapshot(&snaps, &c.local).await {
        state["snapshot"] = json!(rel);
        if let Some(at) = chrono::DateTime::from_timestamp_millis(ms) {
            state["snapshot_at"] = json!(at.to_rfc3339());
        }
    }
    if c.features.ir {
        if let Ok(v) = host
            .api
            .one(api::cmd("GetIrLights", json!({ "channel": c.channel })))
            .await
        {
            let auto = v["IrLights"]["state"].as_str() != Some("Off");
            state["ir_mode"] = json!(if auto { "auto" } else { "off" });
        }
    }
    p.publish_state(&c.id, &state).await?;
    p.set_available(&c.id, c.online).await?;
    let mut targets = vec![(c.id.clone(), Kind::Camera)];

    if c.features.spotlight {
        let id = c.spotlight.clone();
        p.register_device_detailed(
            &id,
            &format!("{} spotlight", c.name),
            Some("light"),
            None,
            None,
            Some(&part_hardware(c)),
        )
        .await?;
        p.register_device_schema(&id, &camera::spotlight_schema())
            .await?;
        p.subscribe_commands(&id).await?;
        let (on, bright) = host
            .api
            .one(api::cmd("GetWhiteLed", json!({ "channel": c.channel })))
            .await
            .map(|v| api::parse_white_led(&v))
            .unwrap_or((false, 100));
        p.publish_state(&id, &light_state(on, bright)).await?;
        host.lights.lock().expect("lights").insert(
            c.channel,
            Light {
                on,
                bright,
                pushed: None,
            },
        );
        p.set_available(&id, c.online).await?;
        targets.push((id, Kind::Spotlight));
    }
    if c.features.siren {
        let id = c.siren.clone();
        p.register_device_detailed(
            &id,
            &format!("{} siren", c.name),
            Some("siren"),
            None,
            None,
            Some(&part_hardware(c)),
        )
        .await?;
        p.register_device_schema_json(&id, &camera::siren_schema())
            .await?;
        p.subscribe_commands(&id).await?;
        // Quiet unless one it started is still sounding (an address reconnecting).
        p.publish_state(&id, &json!({ "on": ctx.sirens.sounding(&id) }))
            .await?;
        p.set_available(&id, c.online).await?;
        targets.push((id, Kind::Siren));
    }
    let mut t = ctx.targets.lock().expect("targets");
    for (id, kind) in targets {
        t.insert(
            id,
            Target {
                host: host.clone(),
                channel: c.channel,
                camera: c.id.clone(),
                kind,
            },
        );
    }
    Ok(())
}

/// Add a camera's two streams (`camera::stream_names`) to go2rtc.
async fn put_streams(g: &Go2rtc, host: &Host, c: &Cam) -> Result<()> {
    let (sub, hd) = camera::stream_names(&c.local);
    let e = &host.entry;
    let (s_sub, s_main) =
        camera::rtsp_sources(&e.address, e.rtsp_port, &e.username, &e.password, c.channel);
    g.put(&sub, &s_sub).await?;
    g.put(&hd, &s_main).await
}

/// How often go2rtc is asked whether it is there.
pub const GO2RTC_CHECK_EVERY: Duration = Duration::from_secs(60);

/// Whether go2rtc answers, said as its alert. Back after it didn't, the
/// cameras' streams are added again (they may never have been, if it was
/// down when the cameras were), and the alert clears.
pub async fn check_go2rtc(ctx: &Ctx, hosts: &[Arc<Host>]) {
    let Some(g) = &ctx.go2rtc else {
        return;
    };
    let was_down = ctx
        .alerts
        .lock()
        .expect("alerts")
        .keys()
        .any(|(topic, _)| topic == "go2rtc_unreachable");
    if !g.alive().await {
        ctx.alert(
            "go2rtc_unreachable",
            "",
            Some("go2rtc isn't answering, so there's no live video.".to_string()),
        )
        .await;
        return;
    }
    if !was_down {
        return;
    }
    let mut failed = None;
    if ctx.cfg.go2rtc.add_streams {
        for h in hosts {
            for c in h.cams.lock().await.iter() {
                if let Err(e) = put_streams(g, h, c).await {
                    failed = Some(e);
                }
            }
        }
    }
    ctx.alert(
        "go2rtc_unreachable",
        "",
        failed.map(|e| format!("go2rtc didn't take the cameras' streams: {e}")),
    )
    .await;
}

/// While push is up, asking is only a backstop.
const ASK_WHILE_PUSHING: Duration = Duration::from_secs(30);

/// How often an NVR or Hub is asked which cameras it has: one added, taken
/// away, or given its uid since is then registered or retired.
const LOOK_FOR_CAMERAS: Duration = Duration::from_secs(300);

/// Whether an NVR's cameras differ from those registered: a camera in a slot
/// not registered (once the NVR gives its uid, which its id is made from), or
/// a registered one whose slot is now empty or gone.
fn cameras_changed(known: &[u32], now: &[api::ChannelInfo]) -> bool {
    let now: Vec<&api::ChannelInfo> = now.iter().filter(|c| !c.empty()).collect();
    let added = now
        .iter()
        .any(|c| !known.contains(&c.channel) && !c.uid.trim().is_empty());
    let gone = known.iter().any(|k| !now.iter().any(|c| c.channel == *k));
    added || gone
}

/// Ask what each camera sees, every `poll_secs` (rarely while push is up),
/// until the address stops answering.
async fn watch(ctx: &Arc<Ctx>, host: &Arc<Host>) -> Result<()> {
    let every = Duration::from_secs(ctx.cfg.poll_secs.max(1));
    let mut ticks: u64 = 0;
    let mut use_events = true;
    let mut events_refused = 0;
    let mut since = Duration::ZERO;
    let mut looked = Instant::now();
    // Channels whose GetEvents is failing, said once each.
    let mut failing: std::collections::HashSet<u32> = std::collections::HashSet::new();
    loop {
        tokio::time::sleep(every).await;
        since += every;
        if host.pushing.load(std::sync::atomic::Ordering::Relaxed) && since < ASK_WHILE_PUSHING {
            continue;
        }
        since = Duration::ZERO;
        ticks += 1;
        // An NVR's cameras come and go: look again now and then.
        let hub = *host.hub.lock().expect("hub");
        if hub && (ticks.is_multiple_of(30) || looked.elapsed() >= LOOK_FOR_CAMERAS) {
            looked = Instant::now();
            let chans = api::parse_channels(
                &host
                    .api
                    .one(api::cmd("GetChannelstatus", json!({})))
                    .await?,
            );
            let changed = {
                let mut cams = host.cams.lock().await;
                for c in cams.iter_mut() {
                    if let Some(ch) = chans.iter().find(|x| x.channel == c.channel) {
                        if ch.online != c.online {
                            c.online = ch.online;
                            for id in c.device_ids() {
                                if let Err(e) = ctx.publisher.set_available(&id, ch.online).await {
                                    warn!(device = %id, error = %e, "Camera {id} went {} on Reolink {}, but telling homeCore failed: {e}. homeCore shows the old state until it changes again", if ch.online { "online" } else { "offline" }, host.entry.id);
                                }
                            }
                        }
                    }
                }
                let known: Vec<u32> = cams.iter().map(|c| c.channel).collect();
                cameras_changed(&known, &chans)
            };
            if changed {
                // Registered afresh, as on reconnecting: new cameras added,
                // removed ones retired.
                info!(host = %host.entry.id, "The cameras on Reolink {} changed (one added or taken off); registering them again", host.entry.id);
                connect(ctx, host).await?;
            }
        }
        let channels: Vec<u32> = host
            .cams
            .lock()
            .await
            .iter()
            .filter(|c| c.online)
            .map(|c| c.channel)
            .collect();
        if channels.is_empty() {
            continue;
        }
        let now: Vec<(u32, Detections)> = if use_events {
            let cmds: Vec<Value> = channels
                .iter()
                .map(|ch| api::cmd("GetEvents", json!({ "channel": ch })))
                .collect();
            let r = host.api.call(&cmds).await?;
            if events_unsupported(&r, &mut events_refused) {
                // Older firmware: the pair from now on.
                use_events = false;
                continue;
            }
            let mut out = Vec::new();
            for (ch, x) in channels.iter().zip(r) {
                match x {
                    Ok(v) => {
                        if failing.remove(ch) {
                            info!(host = %host.entry.id, channel = ch + 1, "Camera {} on Reolink {} answers what it detects again", ch + 1, host.entry.id);
                        }
                        out.push((*ch, api::parse_events(&v).0));
                    }
                    // Said once, not every poll, until it answers again.
                    Err(e) => {
                        if failing.insert(*ch) {
                            warn!(host = %host.entry.id, channel = ch + 1, error = %e, "Could not read what camera {} on Reolink {} detects: {e}. Asked again every read; said once until it answers", ch + 1, host.entry.id);
                        }
                    }
                }
            }
            out
        } else {
            let mut out = Vec::new();
            for ch in &channels {
                out.push((*ch, read_events(host, *ch).await?.0));
            }
            out
        };
        for (ch, d) in now {
            seen(ctx, host, ch, d).await;
        }
        read_lights(ctx, host).await;
        ctx.set_status(
            &host.entry.id,
            json!({ "ok": true, "watching": channels.len() }),
        );
    }
}

/// Rounds of `GetEvents` all refused, for no reason that says it isn't
/// there, before it is given up all the same.
const EVENTS_REFUSED_ROUNDS: u32 = 3;

/// Whether the answers to `GetEvents` say the firmware hasn't it: every one
/// refused as not supported, or every one refused `EVENTS_REFUSED_ROUNDS`
/// rounds in a row (`refused` counts them). A moment's refusal is not
/// enough: the older pair has no doorbell.
fn events_unsupported(r: &[std::result::Result<Value, api::ApiError>], refused: &mut u32) -> bool {
    if r.is_empty() || r.iter().any(|x| x.is_ok()) {
        *refused = 0;
        return false;
    }
    let not_there = r.iter().all(|x| {
        x.as_ref()
            .err()
            .is_some_and(|e| e.rsp_code == -9 || e.detail.contains("not support"))
    });
    *refused += 1;
    not_there || *refused >= EVENTS_REFUSED_ROUNDS
}

/// Events by push, for as long as the plugin runs: connect, sign in,
/// subscribe, and hand each to `seen` as asking does. Down, asking carries on
/// every `poll_secs` and an alert says so; it's tried again with a growing
/// wait, and ten minutes after a refused sign-in.
async fn push_loop(ctx: Arc<Ctx>, host: Arc<Host>) {
    use std::sync::atomic::Ordering;
    let e = &host.entry;
    let addr = e
        .address
        .split(':')
        .next()
        .unwrap_or(&e.address)
        .to_string();
    let mut wait = Duration::from_secs(5);
    loop {
        // Only once the address has answered and its cameras are known.
        if host.cams.lock().await.is_empty() {
            tokio::time::sleep(Duration::from_secs(2)).await;
            continue;
        }
        match crate::push::Push::connect(&addr, e.push_port, &e.username, &e.password).await {
            Ok(mut p) => {
                info!(host = %e.id, "Reolink {} sends motion and other events by push now, so they arrive at once instead of on the next read", e.id);
                host.pushing.store(true, Ordering::Relaxed);
                ctx.alert("push_down", &e.id, None).await;
                wait = Duration::from_secs(5);
                let why = loop {
                    match p.next().await {
                        Ok(crate::push::Pushed::Sirens(list)) => {
                            heard_sirens(&ctx, &host, &list).await;
                        }
                        Ok(crate::push::Pushed::Lights(list)) => {
                            for (channel, on) in list {
                                light_now(&ctx, &host, channel, on, None, true).await;
                            }
                        }
                        Ok(crate::push::Pushed::Seen(list)) => {
                            for s in list {
                                let d = Detections {
                                    motion: s.motion,
                                    person: s.person,
                                    vehicle: s.vehicle,
                                    animal: s.animal,
                                    package: s.package,
                                    visitor: s.visitor,
                                };
                                seen(&ctx, &host, s.channel, d).await;
                            }
                        }
                        Err(err) => break err,
                    }
                };
                host.pushing.store(false, Ordering::Relaxed);
                let why = crate::redact::redact(&why.to_string());
                warn!(host = %e.id, error = %why, "Reolink {} stopped pushing events: {why}. Events are asked for every {} s meanwhile; connecting push again in {} s", e.id, ctx.cfg.poll_secs, wait.as_secs());
            }
            Err(err) => {
                let refused = err.downcast_ref::<api::LoginRefused>().is_some();
                let why = crate::redact::redact(&err.to_string());
                warn!(host = %e.id, error = %why, "Could not start push events from Reolink {}: {why}. Events are asked for every {} s instead; trying push again in {} s", e.id, ctx.cfg.poll_secs, if refused { AFTER_REFUSAL } else { wait }.as_secs());
                ctx.alert(
                    "push_down",
                    &e.id,
                    Some(format!(
                        "{} isn't pushing events ({err}), so they're asked for every {} s.",
                        host.label(),
                        ctx.cfg.poll_secs
                    )),
                )
                .await;
                if refused {
                    tokio::time::sleep(AFTER_REFUSAL).await;
                    continue;
                }
            }
        }
        tokio::time::sleep(wait).await;
        wait = (wait * 2).min(Duration::from_secs(300));
    }
}

/// Sirens sounding or quiet, as the address pushed it: published for the
/// cameras that have a siren here.
// A spotlight's state as homeCore holds it: off is brightness 0.
fn light_state(on: bool, bright: u8) -> Value {
    json!({ "on": on, "brightness_pct": if on { bright } else { 0 } })
}

/// A spotlight is on or off now (push, or a read): publish it if that's news.
/// A read gives its brightness too; push only on or off, which keeps the last.
async fn light_now(
    ctx: &Ctx,
    host: &Arc<Host>,
    channel: u32,
    on: bool,
    bright: Option<u8>,
    by_push: bool,
) {
    let id = {
        let cams = host.cams.lock().await;
        match cams
            .iter()
            .find(|c| c.channel == channel && c.features.spotlight)
        {
            Some(c) => c.spotlight.clone(),
            None => return,
        }
    };
    let publish = {
        let mut lights = host.lights.lock().expect("lights");
        let l = lights.entry(channel).or_insert(Light {
            on: !on,
            bright: 100,
            pushed: None,
        });
        if by_push {
            l.pushed = Some(Instant::now());
        } else if l.pushed.is_some_and(|t| t.elapsed() < PUSH_WINS) {
            return;
        }
        let bright = bright.unwrap_or(l.bright);
        let news = l.on != on || (on && l.bright != bright);
        l.on = on;
        l.bright = bright;
        news.then(|| light_state(on, bright))
    };
    if let Some(state) = publish {
        if let Err(e) = ctx.publisher.publish_state_partial(&id, &state).await {
            warn!(device = %id, error = %e, "Could not publish the spotlight {id} as {}: {e}. homeCore shows its old state until the light next changes", if on { "on" } else { "off" });
        }
    }
}

/// Read every spotlight the cameras have, as a backstop to push: a light the
/// camera turned on or off itself shows here if push didn't say.
async fn read_lights(ctx: &Ctx, host: &Arc<Host>) {
    let channels: Vec<u32> = host
        .cams
        .lock()
        .await
        .iter()
        .filter(|c| c.online && c.features.spotlight)
        .map(|c| c.channel)
        .collect();
    if channels.is_empty() {
        return;
    }
    let cmds: Vec<Value> = channels
        .iter()
        .map(|ch| api::cmd("GetWhiteLed", json!({ "channel": ch })))
        .collect();
    let Ok(answers) = host.api.call(&cmds).await else {
        return;
    };
    for (ch, a) in channels.iter().zip(answers) {
        if let Ok(v) = a {
            let (on, bright) = api::parse_white_led(&v);
            light_now(ctx, host, *ch, on, Some(bright), false).await;
        }
    }
}

async fn heard_sirens(ctx: &Ctx, host: &Arc<Host>, list: &[(u32, bool)]) {
    let cams = host.cams.lock().await;
    for (channel, on) in list {
        if let Some(c) = cams
            .iter()
            .find(|c| c.channel == *channel && c.features.siren)
        {
            ctx.sirens.heard(host, *channel, &c.siren, *on);
        }
    }
}

/// Publish what changed for one camera; a new detection gets a snapshot.
async fn seen(ctx: &Arc<Ctx>, host: &Arc<Host>, channel: u32, d: Detections) {
    let (cam, before, snap) = {
        let mut cams = host.cams.lock().await;
        let Some(c) = cams.iter_mut().find(|c| c.channel == channel) else {
            return;
        };
        if c.seen == d {
            return;
        }
        let before = c.seen;
        c.seen = d;
        let snap = d.began(&before) && c.last_snap.is_none_or(|t| t.elapsed() >= SNAP_EVERY);
        if snap {
            c.last_snap = Some(Instant::now());
        }
        (c.clone(), before, snap)
    };
    let p = &ctx.publisher;
    if let Err(e) = p
        .publish_state_partial(&cam.id, &camera::detections_state(&d, &cam.features))
        .await
    {
        warn!(device = %cam.id, error = %e, "Could not publish what camera {} detects to homeCore: {e}. homeCore shows the old detections until they next change", cam.id);
    }
    // A press is a moment: set, then cleared, so the same button twice is two.
    if cam.features.doorbell && d.visitor && !before.visitor {
        for pushed in [json!({ "pushed": 1 }), json!({ "pushed": null })] {
            if let Err(e) = p.publish_state_partial(&cam.id, &pushed).await {
                warn!(device = %cam.id, error = %e, "Could not publish the doorbell press on {}: {e}. Automations on the press may not run for this one", cam.id);
            }
        }
    }
    // Beside the events, not in their way: a camera can take 15 s to send
    // a still, and the next event (this one clearing, the doorbell) waits
    // for nothing.
    if snap {
        let (ctx, host) = (ctx.clone(), host.clone());
        tokio::spawn(async move {
            if let Err(e) = snapshot(&ctx, &host, &cam).await {
                let why = crate::redact::redact(&e.to_string());
                warn!(camera = %cam.id, error = %why, "Could not take a still from camera {} after it detected something: {why}. Its last still stays until the next detection", cam.id);
            }
        });
    }
}

/// Take a still, keep it by a new name, and drop the oldest past `snapshots_kept`.
pub async fn snapshot(ctx: &Ctx, host: &Host, cam: &Cam) -> Result<String> {
    let bytes = host.api.snap(cam.channel).await?;
    let at = chrono::Utc::now();
    let rel = format!("snap/{}-{}.jpg", cam.local, at.timestamp_millis());
    let dir = ctx.files_dir.join("snap");
    tokio::fs::create_dir_all(&dir).await?;
    tokio::fs::write(ctx.files_dir.join(&rel), &bytes).await?;
    prune(&dir, &cam.local, ctx.cfg.snapshots_kept.max(1)).await;
    ctx.publisher
        .publish_state_partial(
            &cam.id,
            &json!({ "snapshot": rel, "snapshot_at": at.to_rfc3339() }),
        )
        .await?;
    Ok(rel)
}

/// A camera's snapshot files, by when they were taken.
async fn snapshots_of(dir: &std::path::Path, camera: &str) -> Vec<(i64, std::path::PathBuf)> {
    let Ok(mut rd) = tokio::fs::read_dir(dir).await else {
        return Vec::new();
    };
    let prefix = format!("{camera}-");
    let mut mine = Vec::new();
    while let Ok(Some(e)) = rd.next_entry().await {
        let n = e.file_name().to_string_lossy().to_string();
        if let Some(ms) = n
            .strip_prefix(&prefix)
            .and_then(|r| r.strip_suffix(".jpg"))
            .and_then(|r| r.parse::<i64>().ok())
        {
            mine.push((ms, e.path()));
        }
    }
    mine.sort();
    mine
}

/// The newest one, as the files folder names it.
async fn newest_snapshot(dir: &std::path::Path, camera: &str) -> Option<(String, i64)> {
    let (ms, _) = snapshots_of(dir, camera).await.pop()?;
    Some((format!("snap/{camera}-{ms}.jpg"), ms))
}

/// The camera's snapshots past the newest `keep`, removed.
async fn prune(dir: &std::path::Path, camera: &str, keep: usize) {
    let mine = snapshots_of(dir, camera).await;
    let extra = mine.len().saturating_sub(keep);
    for (_, path) in mine.into_iter().take(extra) {
        // Gone already is fine; anything else leaves stills piling up.
        if let Err(e) = tokio::fs::remove_file(&path).await {
            if e.kind() != std::io::ErrorKind::NotFound {
                warn!(file = %path.display(), error = %e, "Could not remove the old still {} of camera {camera}: {e}. Tried again after the next still; check the files folder's permissions", path.display());
            }
        }
    }
}

/// "a, b and c".
fn list(items: &[&str]) -> String {
    match items {
        [] => String::new(),
        [one] => one.to_string(),
        [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
    }
}

/// How a command that worked is confirmed to core.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Done {
    /// By state published for it, carrying its correlation.
    Echoed,
    /// By nothing it changed: a `cmd/result` says it worked (a snapshot, a
    /// turn). Once this plugin has sent any `cmd/result`, core waits for one
    /// or the other for every command.
    Unsaid,
}

/// Carry out a command for one of this plugin's devices.
pub async fn command(ctx: &Ctx, device_id: &str, payload: &Value) -> Result<Done> {
    let t = ctx
        .targets
        .lock()
        .expect("targets")
        .get(device_id)
        .cloned()
        .ok_or_else(|| anyhow!("not one of this plugin's devices"))?;
    let h = &t.host;
    let p = &ctx.publisher;
    let action = payload.get("action").and_then(Value::as_str);
    match t.kind {
        Kind::Spotlight => {
            let (want_on, level) = spotlight_want(payload)?;
            h.api
                .one(api::set_spotlight(t.channel, want_on, level))
                .await?;
            // What was asked, now: an NVR answers a read straight after with
            // the camera's state from before the command.
            let asked = match (want_on, level) {
                (false, _) => json!({ "on": false, "brightness_pct": 0 }),
                (true, Some(l)) => json!({ "on": true, "brightness_pct": l }),
                // On at its own brightness: that stays as last read.
                (true, None) => json!({ "on": true }),
            };
            p.publish_state_partial_for_command(device_id, &asked, payload, p.plugin_id())
                .await?;
            // Then what it is, once the camera has caught up.
            tokio::time::sleep(LED_SETTLES).await;
            if let Ok(v) = h
                .api
                .one(api::cmd("GetWhiteLed", json!({ "channel": t.channel })))
                .await
            {
                let (on, bright) = api::parse_white_led(&v);
                p.publish_state_partial(device_id, &light_state(on, bright))
                    .await?;
                if let Some(l) = h.lights.lock().expect("lights").get_mut(&t.channel) {
                    l.on = on;
                    l.bright = bright;
                }
            }
            Ok(Done::Echoed)
        }
        // Its `on`, published with the command (`Sirens::report`).
        Kind::Siren => {
            ctx.sirens.command(h, t.channel, device_id, payload).await?;
            Ok(Done::Echoed)
        }
        Kind::Camera => match action {
            Some("take_snapshot") => {
                let cam = cam_of(h, &t.camera).await?;
                snapshot(ctx, h, &cam).await?;
                Ok(Done::Unsaid)
            }
            Some("ptz_move") => {
                let dir = payload["direction"].as_str().unwrap_or_default();
                let op = api::ptz_op(dir).ok_or_else(|| anyhow!("no such direction: {dir}"))?;
                let ms = payload["duration_ms"]
                    .as_u64()
                    .unwrap_or(500)
                    .clamp(100, 5000);
                h.api.one(api::ptz(t.channel, op, 32, None)).await?;
                tokio::time::sleep(Duration::from_millis(ms)).await;
                h.api.one(api::ptz(t.channel, "Stop", 32, None)).await?;
                Ok(Done::Unsaid)
            }
            Some("goto_preset") => {
                let id = payload["preset"]
                    .as_u64()
                    .or_else(|| payload["preset"].as_str().and_then(|s| s.parse().ok()))
                    .ok_or_else(|| anyhow!("which preset?"))?;
                h.api
                    .one(api::ptz(t.channel, "ToPos", 32, Some(id as u32)))
                    .await?;
                Ok(Done::Unsaid)
            }
            Some(other) => anyhow::bail!("unknown action: {other}"),
            None => {
                let Some(mode) = payload.get("ir_mode") else {
                    anyhow::bail!("a camera takes `ir_mode` or one of its actions");
                };
                let auto = ir_auto(mode)?;
                h.api.one(api::set_ir(t.channel, auto)).await?;
                // Partial: a full state of `ir_mode` alone would replace the
                // camera's whole state, its stream and readings with it.
                p.publish_state_partial_for_command(
                    device_id,
                    &json!({ "ir_mode": if auto { "auto" } else { "off" } }),
                    payload,
                    p.plugin_id(),
                )
                .await?;
                Ok(Done::Echoed)
            }
        },
    }
}

/// What a spotlight command asks: on or off, and the level to light at.
/// `on: false` is off, whatever level comes with it; a level of 0 is off.
fn spotlight_want(payload: &Value) -> Result<(bool, Option<u8>)> {
    let on = match payload.get("on") {
        None => None,
        Some(Value::Bool(b)) => Some(*b),
        Some(v) => anyhow::bail!("`on` takes true or false, not {v}"),
    };
    let pct = match payload.get("brightness_pct") {
        None => None,
        Some(v) => match v.as_f64() {
            Some(p) => Some(p),
            None => anyhow::bail!("`brightness_pct` takes a number, not {v}"),
        },
    };
    Ok(match (on, pct) {
        (Some(false), _) => (false, None),
        (_, Some(p)) => match camera::spotlight_level(p) {
            Some(l) => (true, Some(l)),
            None => (false, None),
        },
        (Some(o), None) => (o, None),
        (None, None) => anyhow::bail!("a spotlight takes `on` or `brightness_pct`"),
    })
}

/// `ir_mode` as infrared on when dark (`auto`) or not at all (`off`).
fn ir_auto(mode: &Value) -> Result<bool> {
    match mode.as_str() {
        Some("auto") => Ok(true),
        Some("off") => Ok(false),
        _ => anyhow::bail!("`ir_mode` is \"auto\" or \"off\", not {mode}"),
    }
}

/// Say how a command went when it failed, on `cmd/result`, so the rule run
/// or person that sent it learns now rather than after core's wait. One that
/// worked is confirmed by the state published for it.
pub async fn report_failure(ctx: &Ctx, device_id: &str, command: &Value, e: &anyhow::Error) {
    let why = crate::redact::redact(&format!("{e:#}"));
    warn!(device_id = %device_id, error = %why, "A command for {device_id} failed: {why}. The reason is sent back to homeCore; nothing is retried");
    let said = plugin_sdk_rs::CommandResult::failed(error_code(&why), why).for_command(command);
    if let Err(e) = ctx.publisher.publish_command_result(device_id, &said).await {
        tracing::debug!(device_id = %device_id, error = %crate::redact::redact(&e.to_string()), "command result not published");
    }
}

/// The `cmd/result` code for why a command failed.
pub fn error_code(why: &str) -> &'static str {
    let l = why.to_ascii_lowercase();
    if l.contains("not one of this plugin's devices") || l.contains("no such camera") {
        "not_found"
    } else if l.contains(" takes ")
        || l.contains("unknown action")
        || l.contains("no such direction")
        || l.contains("which preset")
        || l.contains(" is \"auto\" or \"off\"")
    {
        "invalid_params"
    } else if l.contains("didn't answer")
        || l.contains("refused the connection")
        || l.contains("broke off")
    {
        "unreachable"
    } else {
        "rejected"
    }
}

/// A camera's device id and its spotlight's and siren's, from its local id.
fn device_ids(p: &DevicePublisher, local: &str) -> Option<(String, String, String)> {
    let id = p.device_id(local).ok()?;
    let child = |kind| camera::child_local(local, kind).and_then(|c| p.device_id(&c).ok());
    Some((id, child("spotlight")?, child("siren")?))
}

async fn cam_of(h: &Host, id: &str) -> Result<Cam> {
    h.cams
        .lock()
        .await
        .iter()
        .find(|c| c.id == id)
        .cloned()
        .ok_or_else(|| anyhow!("no such camera"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A spotlight told off stays off, whatever level comes with it (a
    /// scene keeps both), and a level that isn't a number, or nothing it
    /// takes, is refused rather than passing as done.
    #[test]
    fn a_spotlight_command_says_what_it_asks_or_is_refused() {
        assert_eq!(
            spotlight_want(&json!({ "on": true })).unwrap(),
            (true, None)
        );
        assert_eq!(
            spotlight_want(&json!({ "brightness_pct": 40 })).unwrap(),
            (true, Some(40))
        );
        assert_eq!(
            spotlight_want(&json!({ "brightness_pct": 0 })).unwrap(),
            (false, None)
        );
        assert_eq!(
            spotlight_want(&json!({ "on": false, "brightness_pct": 50 })).unwrap(),
            (false, None)
        );
        assert_eq!(
            spotlight_want(&json!({ "on": true, "brightness_pct": 50 })).unwrap(),
            (true, Some(50))
        );
        for bad in [
            json!({ "brightness_pct": "bright" }),
            json!({ "on": "yes" }),
            json!({ "_hc": {} }),
        ] {
            assert!(spotlight_want(&bad).is_err(), "{bad}");
        }
    }

    /// A command that fails is said to have failed, with why — not left for
    /// core to call a timeout.
    #[tokio::test]
    async fn a_failed_command_is_said_with_a_code() {
        let ctx = Ctx {
            sirens: crate::siren::Sirens::new(60, 3).0,
            publisher: DevicePublisher::test_instance("plugin.reolink"),
            cfg: ReolinkSection::default(),
            files_dir: PathBuf::new(),
            go2rtc: None,
            targets: Mutex::new(HashMap::new()),
            alerts: Mutex::new(HashMap::new()),
            status: Mutex::new(HashMap::new()),
            hosts: 0,
            live: Mutex::new(HashMap::new()),
        };
        let e = command(&ctx, "reolink.gone", &json!({ "on": true }))
            .await
            .unwrap_err();
        assert_eq!(error_code(&format!("{e:#}")), "not_found");
        for (why, code) in [
            (
                spotlight_want(&json!({ "on": "yes" })).unwrap_err(),
                "invalid_params",
            ),
            (ir_auto(&json!("on")).unwrap_err(), "invalid_params"),
            (
                crate::siren::want(&json!({ "on": 1 }), 3).unwrap_err(),
                "invalid_params",
            ),
            (
                anyhow!("https://10.0.0.5 didn't answer in 15 s. Is the address right?"),
                "unreachable",
            ),
            (anyhow!("ability error (-26)"), "rejected"),
        ] {
            assert_eq!(error_code(&format!("{why:#}")), code, "{why}");
        }
    }

    fn bare_ctx(go2rtc: Option<Go2rtc>) -> Ctx {
        Ctx {
            sirens: crate::siren::Sirens::new(60, 3).0,
            publisher: DevicePublisher::test_instance("plugin.reolink"),
            cfg: ReolinkSection::default(),
            files_dir: PathBuf::new(),
            go2rtc,
            targets: Mutex::new(HashMap::new()),
            alerts: Mutex::new(HashMap::new()),
            status: Mutex::new(HashMap::new()),
            hosts: 1,
            live: Mutex::new(HashMap::new()),
        }
    }

    /// A go2rtc on a local port: answers everything, and keeps each
    /// request's first line.
    async fn fake_go2rtc() -> (String, Arc<Mutex<Vec<String>>>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let got = Arc::new(Mutex::new(Vec::new()));
        let g = got.clone();
        tokio::spawn(async move {
            while let Ok((mut s, _)) = listener.accept().await {
                let mut buf = [0u8; 4096];
                let n = s.read(&mut buf).await.unwrap_or(0);
                let head = String::from_utf8_lossy(&buf[..n]).to_string();
                g.lock()
                    .unwrap()
                    .push(head.lines().next().unwrap_or_default().to_string());
                let _ = s
                    .write_all(
                        b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\n{}",
                    )
                    .await;
            }
        });
        (url, got)
    }

    /// go2rtc down when the cameras were added: its alert clears, and the
    /// cameras' streams are added, once it answers — not only when a camera
    /// next reconnects. And one that stops answering is said.
    #[tokio::test]
    async fn go2rtc_coming_back_clears_its_alert_and_gets_the_streams() {
        let (url, got) = fake_go2rtc().await;
        let ctx = bare_ctx(Some(Go2rtc::new(&url).unwrap()));
        ctx.alert(
            "go2rtc_unreachable",
            "",
            Some("go2rtc isn't answering".into()),
        )
        .await;
        let entry = serde_json::from_value(json!({
            "id": "drive", "address": "10.0.0.5", "password": "pw", "https": false
        }))
        .unwrap();
        let host = Host::new(entry).unwrap();
        host.cams.lock().await.push(Cam {
            id: "reolink.c1234".into(),
            local: "c1234".into(),
            spotlight: "reolink.c1234_spotlight".into(),
            siren: "reolink.c1234_siren".into(),
            channel: 0,
            name: "Drive".into(),
            model: "RLC".into(),
            firmware: String::new(),
            online: true,
            features: Features::default(),
            presets: vec![],
            seen: Detections::default(),
            last_snap: None,
        });
        check_go2rtc(&ctx, std::slice::from_ref(&host)).await;
        assert!(ctx.alerts.lock().unwrap().is_empty(), "the alert stayed");
        let puts: Vec<String> = got
            .lock()
            .unwrap()
            .iter()
            .filter(|l| l.starts_with("PUT"))
            .cloned()
            .collect();
        assert_eq!(puts.len(), 2, "{puts:?}");
        assert!(puts[0].contains("name=reolink_c1234&"), "{puts:?}");
        // Answering and nothing to do: nothing is put again.
        check_go2rtc(&ctx, std::slice::from_ref(&host)).await;
        assert_eq!(
            got.lock()
                .unwrap()
                .iter()
                .filter(|l| l.starts_with("PUT"))
                .count(),
            2
        );

        let gone = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            format!("http://{}", l.local_addr().unwrap())
        };
        let ctx = bare_ctx(Some(Go2rtc::new(&gone).unwrap()));
        check_go2rtc(&ctx, &[host]).await;
        assert_eq!(ctx.alerts.lock().unwrap().len(), 1);
    }

    /// A detection's snapshot is taken beside it, not in its way: a camera
    /// slow to send a still (up to 15 s) mustn't hold up the next event —
    /// the detection clearing, the doorbell — behind it, by push or asking.
    #[tokio::test]
    async fn a_slow_snapshot_holds_up_no_event() {
        // Takes the connection and never answers.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((s, _)) = listener.accept().await {
                held.push(s);
            }
        });
        let dir = tempfile::tempdir().unwrap();
        let mut ctx = bare_ctx(None);
        ctx.files_dir = dir.path().to_path_buf();
        let ctx = Arc::new(ctx);
        let entry = serde_json::from_value(json!({
            "id": "drive", "address": addr, "password": "pw", "https": false
        }))
        .unwrap();
        let host = Host::new(entry).unwrap();
        host.cams.lock().await.push(Cam {
            id: "reolink.c1234".into(),
            local: "c1234".into(),
            spotlight: "reolink.c1234_spotlight".into(),
            siren: "reolink.c1234_siren".into(),
            channel: 0,
            name: "Drive".into(),
            model: "RLC".into(),
            firmware: String::new(),
            online: true,
            features: Features::default(),
            presets: vec![],
            seen: Detections::default(),
            last_snap: None,
        });
        let motion = Detections {
            motion: true,
            ..Default::default()
        };
        let took = tokio::time::timeout(Duration::from_secs(2), seen(&ctx, &host, 0, motion)).await;
        assert!(took.is_ok(), "the event waited on its snapshot");
        assert_eq!(host.cams.lock().await[0].seen, motion);
    }

    /// Only firmware without `GetEvents` moves to the older pair, which has
    /// no doorbell: a moment's refusal (a busy NVR, a session to renew)
    /// mustn't leave a doorbell's presses unseen until it reconnects.
    #[test]
    fn only_firmware_without_get_events_gives_it_up() {
        let refused = |code: i64, detail: &str| {
            Err(api::ApiError {
                rsp_code: code,
                detail: detail.into(),
            })
        };
        let mut n = 0;
        assert!(events_unsupported(&[refused(-9, "not support")], &mut n));
        let mut n = 0;
        assert!(events_unsupported(
            &[refused(-9, "not support"), refused(-9, "not support")],
            &mut n
        ));
        let mut n = 0;
        assert!(!events_unsupported(&[refused(-17, "rcv failed")], &mut n));
        assert!(!events_unsupported(
            &[refused(-6, "please login first")],
            &mut n
        ));
        // An answer in between starts the count again.
        assert!(!events_unsupported(&[Ok(json!({}))], &mut n));
        assert!(!events_unsupported(&[refused(-17, "rcv failed")], &mut n));
        assert!(!events_unsupported(
            &[refused(-9, "not support"), Ok(json!({}))],
            &mut n
        ));
        assert!(!events_unsupported(&[], &mut n));
        // Refused, whatever the reason, round after round: given up.
        let mut n = 0;
        for _ in 1..EVENTS_REFUSED_ROUNDS {
            assert!(!events_unsupported(&[refused(-1, "x")], &mut n));
        }
        assert!(events_unsupported(&[refused(-1, "x")], &mut n));
    }

    /// A command that worked and changed nothing the camera reports (a turn,
    /// a preset) is said to have worked: once the plugin has sent any
    /// `cmd/result`, core would otherwise call it timed out.
    #[tokio::test]
    async fn a_command_that_worked_unseen_is_said_to_have() {
        let fake = crate::fake::FakeReolink::start().await;
        let ctx = bare_ctx(None);
        let entry = serde_json::from_value(json!({
            "id": "drive", "address": fake.addr, "password": "pw", "https": false
        }))
        .unwrap();
        let host = Host::new(entry).unwrap();
        ctx.targets.lock().unwrap().insert(
            "reolink.c1234".into(),
            Target {
                host: host.clone(),
                channel: 0,
                camera: "reolink.c1234".into(),
                kind: Kind::Camera,
            },
        );
        for cmd in [
            json!({ "action": "goto_preset", "preset": 2 }),
            json!({ "action": "ptz_move", "direction": "left", "duration_ms": 100 }),
        ] {
            assert_eq!(
                command(&ctx, "reolink.c1234", &cmd).await.unwrap(),
                Done::Unsaid,
                "{cmd}"
            );
        }
        assert_eq!(fake.sent()[0]["op"], "ToPos");
    }

    #[test]
    fn infrared_is_auto_or_off_and_nothing_else() {
        assert!(ir_auto(&json!("auto")).unwrap());
        assert!(!ir_auto(&json!("off")).unwrap());
        assert!(ir_auto(&json!("on")).is_err());
        assert!(ir_auto(&json!(true)).is_err());
    }

    #[tokio::test]
    async fn finds_the_newest_still_of_a_camera_and_no_other() {
        let dir = tempfile::tempdir().unwrap();
        for n in [
            "reolink_a-5.jpg",
            "reolink_a-12.jpg",
            "reolink_a_1-99.jpg",
            "notes.txt",
        ] {
            std::fs::write(dir.path().join(n), b"x").unwrap();
        }
        assert_eq!(
            newest_snapshot(dir.path(), "reolink_a").await,
            Some(("snap/reolink_a-12.jpg".to_string(), 12))
        );
        assert_eq!(newest_snapshot(dir.path(), "reolink_b").await, None);
    }

    #[tokio::test]
    async fn keeps_only_the_newest_snapshots_of_each_camera() {
        let dir = tempfile::tempdir().unwrap();
        for ms in [1, 2, 3, 4] {
            std::fs::write(dir.path().join(format!("reolink_a-{ms}.jpg")), b"x").unwrap();
        }
        std::fs::write(dir.path().join("reolink_b-1.jpg"), b"x").unwrap();
        prune(dir.path(), "reolink_a", 2).await;
        let mut left: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
            .collect();
        left.sort();
        assert_eq!(
            left,
            vec!["reolink_a-3.jpg", "reolink_a-4.jpg", "reolink_b-1.jpg"]
        );
    }

    /// A camera's devices: the house's driveway camera (a camera on its own;
    /// the serial is made up, the house's isn't in the replica), and a
    /// camera behind an NVR.
    #[test]
    fn an_nvrs_new_and_removed_cameras_are_noticed() {
        let ch = |channel: u32, uid: &str, online: bool| api::ChannelInfo {
            channel,
            name: if uid.is_empty() && !online {
                String::new()
            } else {
                format!("Cam {channel}")
            },
            online,
            model: String::new(),
            uid: uid.into(),
        };
        let empty = |channel| ch(channel, "", false);
        // As registered: nothing to do, even with empty slots listed.
        assert!(!cameras_changed(
            &[0, 1],
            &[ch(0, "a", true), ch(1, "b", false), empty(2)]
        ));
        // A camera put in slot 3.
        assert!(cameras_changed(
            &[0, 1],
            &[ch(0, "a", true), ch(1, "b", true), ch(2, "c", true)]
        ));
        // One in a slot that has no uid yet: waited for, not added over and over.
        assert!(!cameras_changed(&[0], &[ch(0, "a", true), ch(1, "", true)]));
        // A camera taken away: its slot is empty now.
        assert!(cameras_changed(&[0, 1], &[ch(0, "a", true), empty(1)]));
        // Or no longer listed at all.
        assert!(cameras_changed(&[0, 1], &[ch(0, "a", true)]));
    }

    #[test]
    fn a_cameras_parts_say_which_camera_they_belong_to() {
        let c = Cam {
            id: "reolink.c1234".into(),
            local: "c1234".into(),
            spotlight: "reolink.c1234_spotlight".into(),
            siren: "reolink.c1234_siren".into(),
            channel: 0,
            name: "Front".into(),
            model: "RLC-811A".into(),
            firmware: String::new(),
            online: true,
            features: Features::default(),
            presets: Vec::new(),
            seen: Detections::default(),
            last_snap: None,
        };
        let hw = part_hardware(&c);
        assert_eq!(hw.parent_device_id.as_deref(), Some("reolink.c1234"));
        assert_eq!(hw.manufacturer.as_deref(), Some("Reolink"));
    }

    #[test]
    fn a_cameras_ids_come_from_its_serial() {
        let p = DevicePublisher::test_instance("plugin.reolink");
        let local = camera::camera_local("C1234ABCD5678", None).unwrap();
        assert_eq!(
            device_ids(&p, &local),
            Some((
                "reolink.c1234abcd5678".to_string(),
                "reolink.c1234abcd5678_spotlight".to_string(),
                "reolink.c1234abcd5678_siren".to_string(),
            ))
        );

        let local = camera::camera_local("N0000ABCD9999", Some("95270008A6281Y33")).unwrap();
        assert_eq!(
            device_ids(&p, &local).unwrap().0,
            "reolink.n0000abcd9999_95270008a6281y33"
        );
        // Its streams in go2rtc keep the prefix this plugin owns.
        assert_eq!(
            camera::stream_names(&local).0,
            "reolink_n0000abcd9999_95270008a6281y33"
        );
    }
}
