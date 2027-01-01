//! The plugin's one actor: it owns the [`Controller`] and carries out what it
//! decides — on one task, in order.
//!
//! Every input (a state or availability message, a command, a management
//! action, the tick) arrives here as an [`Event`] over one channel. Nothing
//! else touches the controller, so two messages can never race between
//! deciding and publishing.

use crate::config::{self, AddRequest, Config};
use crate::controller::{Controller, Effect};
use crate::switch::Switcher;
use chrono::Utc;
use plugin_sdk_rs::{DevicePublisher, PluginNotices, PluginStateWriter};
use serde_json::{json, Value};
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};
use tracing::{debug, info, warn};

/// How often holds, quiet sensors, guards and retries are looked at.
pub const TICK: Duration = Duration::from_secs(10);
/// How long stopping waits for the last switch commands (a heater's OFF) to
/// reach homeCore, which kills a plugin 2 s after asking it to stop.
pub const STOP_DRAIN: Duration = Duration::from_millis(1500);

/// One input for the actor.
pub enum Event {
    /// `homecore/devices/{id}/state` (or `/state/partial`) of a subscribed
    /// device, and whether it was the broker's retained copy.
    State(String, Value, bool),
    /// `homecore/devices/{id}/availability` of a subscribed device.
    Availability(String, bool),
    /// `homecore/devices/{id}/schema` of a subscribed device.
    Schema(String, Value),
    /// What homeCore holds for a device not heard from yet: its attributes
    /// and `last_seen` (`current.rs`).
    Current(String, Value, Option<chrono::DateTime<Utc>>),
    /// Which sensors and switches haven't said anything yet.
    Unheard(oneshot::Sender<Vec<String>>),
    /// A command on one of our devices.
    Command(String, Value),
    /// Core's learned-state document for the plugin.
    Learned(Value),
    /// A management action, answered on the oneshot.
    Mgmt(Mgmt, oneshot::Sender<Value>),
    /// How many subscribed devices haven't spoken yet (startup).
    SyncRemaining(oneshot::Sender<Vec<String>>),
    /// Register everything and settle.
    Start,
    /// Stopping: heaters off, then answer.
    Shutdown(oneshot::Sender<()>),
}

/// The plugin's own actions.
pub enum Mgmt {
    Status,
    GetThermostats,
    RecalculateAll {
        force: bool,
    },
    Add(Value),
    Remove(String),
    FixEntry {
        index: usize,
        id: Option<String>,
        setpoint: f64,
    },
    /// homeCore's `device_references`: the sensors and switches named.
    References(Option<Vec<String>>),
    /// homeCore's `replace_device_reference`: use `to` where `from` is named.
    ReplaceReference {
        from: String,
        to: String,
        to_device: Value,
        /// False when homeCore no longer has the old device.
        from_exists: bool,
        dry_run: bool,
        /// Whether whoever asked may command devices, which is what choosing
        /// a thermostat's sensors and switch on its page takes.
        allowed: bool,
    },
}

impl Mgmt {
    /// The action a management command asks for, if it is one of ours.
    pub fn of(cmd: &Value) -> Option<Result<Self, String>> {
        let action = cmd.get("action")?.as_str()?;
        Some(match action {
            "status" => Ok(Mgmt::Status),
            "get_thermostats" => Ok(Mgmt::GetThermostats),
            "recalculate_all" => Ok(Mgmt::RecalculateAll {
                force: cmd.get("force").and_then(Value::as_bool).unwrap_or(false),
            }),
            "add_thermostat" => cmd
                .get("config")
                .cloned()
                .map(Mgmt::Add)
                .ok_or_else(|| "add_thermostat needs `config`".to_string()),
            "remove_thermostat" => cmd
                .get("id")
                .and_then(Value::as_str)
                .map(|s| Mgmt::Remove(s.to_string()))
                .ok_or_else(|| "remove_thermostat needs `id`".to_string()),
            "fix_entry" => match (
                cmd.get("index").and_then(Value::as_u64),
                cmd.get("setpoint").and_then(Value::as_f64),
            ) {
                (Some(index), Some(setpoint)) => Ok(Mgmt::FixEntry {
                    index: index as usize,
                    id: cmd.get("id").and_then(Value::as_str).map(str::to_string),
                    setpoint,
                }),
                _ => Err("fix_entry needs `index` and `setpoint` (°C)".to_string()),
            },
            "device_references" => Ok(Mgmt::References(
                cmd.get("device_ids").and_then(Value::as_array).map(|a| {
                    a.iter()
                        .filter_map(|x| x.as_str().map(str::to_string))
                        .collect()
                }),
            )),
            "replace_device_reference" => match (
                cmd.get("from").and_then(Value::as_str),
                cmd.get("to").and_then(Value::as_str),
            ) {
                (Some(from), Some(to)) if !from.is_empty() && !to.is_empty() && from != to => {
                    Ok(Mgmt::ReplaceReference {
                        from: from.to_string(),
                        to: to.to_string(),
                        to_device: cmd.get("to_device").cloned().unwrap_or(Value::Null),
                        from_exists: cmd
                            .get("from_exists")
                            .and_then(Value::as_bool)
                            .unwrap_or(true),
                        dry_run: cmd.get("dry_run").and_then(Value::as_bool).unwrap_or(false),
                        allowed: plugin_sdk_rs::Caller::from_cmd(cmd)
                            .is_some_and(|c| c.has_scope("devices:command")),
                    })
                }
                _ => Err(
                    "replace_device_reference needs two different ids, `from` and `to`".to_string(),
                ),
            },
            _ => return None,
        })
    }
}

/// The management actions this plugin answers.
#[cfg(test)]
pub const MGMT_ACTIONS: &[&str] = &[
    "status",
    "get_thermostats",
    "recalculate_all",
    "add_thermostat",
    "remove_thermostat",
    "fix_entry",
    "device_references",
    "replace_device_reference",
];

pub struct Bridge {
    ctl: Controller,
    publisher: DevicePublisher,
    switcher: Switcher,
    state_writer: PluginStateWriter,
    notices: PluginNotices,
    config_path: String,
    /// Registrations and plugin alerts that didn't reach the broker, tried
    /// again on the next tick.
    retry: Vec<Effect>,
}

impl Bridge {
    pub fn new(
        ctl: Controller,
        publisher: DevicePublisher,
        switcher: Switcher,
        state_writer: PluginStateWriter,
        notices: PluginNotices,
        config_path: &str,
    ) -> Self {
        Self {
            ctl,
            publisher,
            switcher,
            state_writer,
            notices,
            config_path: config_path.to_string(),
            retry: Vec::new(),
        }
    }

    /// What failed to go out last time, again — a registration only while
    /// its thermostat is still here.
    async fn retry_failed(&mut self) {
        for e in std::mem::take(&mut self.retry) {
            if let Effect::Register(t) = &e {
                if !self.ctl.taken(&t.id) {
                    continue;
                }
            }
            info!(
                "Trying again to {}, which did not reach the broker on an earlier try",
                describe(&e)
            );
            self.apply(e).await;
        }
    }

    /// Subscribe to every sensor's and switch's state and availability, and
    /// our own retained state (for what the last run left), and start
    /// counting who has spoken.
    pub async fn subscribe_initial(&mut self) {
        let external = self.ctl.external_ids();
        let own = self.ctl.own_ids();
        for id in &external {
            self.subscribe(id).await;
        }
        for id in &own {
            if let Err(e) = self.publisher.subscribe_state(id).await {
                warn!(device_id = %id, error = %e, "Could not subscribe to the retained state of {id} (one of this plugin's thermostats): {e}. It starts without the state the last run left, from its settings and learned state");
            }
        }
        info!(
            devices = external.len(),
            own = own.len(),
            "Subscribed to {} sensors and switches and to the state of {} own thermostats; waiting for them to report before starting",
            external.len(),
            own.len()
        );
        let mut all: Vec<String> = external;
        all.extend(own);
        self.ctl.begin_sync(all);
        self.flush().await;
    }

    async fn subscribe(&self, id: &str) {
        if let Err(e) = self.publisher.subscribe_state(id).await {
            warn!(device = %id, error = %e, "Could not subscribe to the state of {id}: {e}. Its changes are not heard over MQTT (only a first reading may come from homeCore's API); restart the plugin to subscribe again");
        }
        if let Err(e) = self.publisher.subscribe_availability(id).await {
            warn!(device = %id, error = %e, "Could not subscribe to whether {id} is online: {e}. Its thermostat does not hear it go offline or come back; restart the plugin to subscribe again");
        }
        // What the device's readings are in, so a sensor in °F is read as °C.
        if let Err(e) = self.publisher.subscribe_schema(id).await {
            warn!(device = %id, error = %e, "Could not subscribe to the schema of {id}: {e}. Its readings are taken as °C; restart the plugin to subscribe again");
        }
    }

    /// Until the channel closes or the plugin stops.
    pub async fn run(mut self, mut rx: mpsc::UnboundedReceiver<Event>) {
        let mut tick = tokio::time::interval(TICK);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                ev = rx.recv() => {
                    let Some(ev) = ev else { break };
                    if let Some(done) = self.handle(ev).await {
                        self.flush().await;
                        // The heaters' OFFs reach homeCore before the plugin exits.
                        self.switcher.drain(STOP_DRAIN).await;
                        let _ = done.send(());
                        break;
                    }
                }
                _ = tick.tick() => {
                    self.retry_failed().await;
                    if self.ctl.started() {
                        self.ctl.tick(Utc::now());
                    }
                }
            }
            self.flush().await;
        }
    }

    /// One event. Returns the shutdown answer when it is time to stop.
    async fn handle(&mut self, ev: Event) -> Option<oneshot::Sender<()>> {
        let now = Utc::now();
        match ev {
            Event::State(id, p, retained) => self.ctl.on_state_retained(&id, &p, retained, now),
            Event::Availability(id, online) => self.ctl.on_availability(&id, online, now),
            Event::Schema(id, s) => self.ctl.on_schema(&id, &s),
            Event::Current(id, p, last_seen) => self.ctl.on_current(&id, &p, last_seen, now),
            Event::Unheard(tx) => {
                let _ = tx.send(self.ctl.unheard());
            }
            Event::Command(id, p) => self.ctl.on_command(&id, &p, now),
            Event::Learned(doc) => self.ctl.apply_learned(&doc, Utc::now()),
            Event::SyncRemaining(tx) => {
                let _ = tx.send(self.ctl.sync_remaining());
            }
            Event::Start => {
                self.ctl.start(now);
                if let Err(e) = self.publisher.publish_plugin_status("active").await {
                    warn!(error = %e, "Started, but could not tell homeCore the plugin is active: {e}. Not tried again; the thermostats run regardless");
                }
            }
            Event::Mgmt(m, tx) => {
                let answer = self.mgmt(m).await;
                let _ = tx.send(answer);
            }
            Event::Shutdown(tx) => {
                self.ctl.shutdown();
                return Some(tx);
            }
        }
        None
    }

    async fn mgmt(&mut self, m: Mgmt) -> Value {
        let now = Utc::now();
        let err = |e: String| json!({ "status": "error", "error": e });
        match m {
            Mgmt::Status => {
                let mut s = self.ctl.status();
                s["status"] = json!("ok");
                s
            }
            Mgmt::GetThermostats => json!({ "status": "ok", "thermostats": self.ctl.entries() }),
            Mgmt::RecalculateAll { force } => {
                info!(force, "Recalculating every thermostat now, as asked through homeCore (force: {force})");
                self.ctl.recalculate_all(force, now);
                json!({ "status": "ok", "force": force })
            }
            Mgmt::Add(v) => {
                let req: AddRequest = match serde_json::from_value(v) {
                    Ok(r) => r,
                    Err(e) => return err(format!("invalid thermostat: {e}")),
                };
                if self.ctl.is_ours(&req.actuator_device_id) {
                    return err("a thermostat can't switch a thermostat".into());
                }
                if req.sensor_device_ids.contains(&req.actuator_device_id)
                    && !req.actuator_device_id.is_empty()
                {
                    return err("its switch can't be one of its sensors".into());
                }
                let entry = {
                    let ctl = &self.ctl;
                    match req.into_entry(&|id| ctl.taken(id)) {
                        Ok(e) => e,
                        Err(e) => return err(e),
                    }
                };
                if let Err(e) = config::append_entry(&self.config_path, &entry) {
                    return err(format!("couldn't write the settings file: {e}"));
                }
                info!(id = %entry.id, "Added thermostat {} ({}), as asked through homeCore; saved to {}", entry.name, entry.id, self.config_path);
                let id = entry.id.clone();
                self.ctl.add(entry, now);
                // homeCore restarts the plugin for the file it just changed;
                // it is running already, so nothing waits on that.
                json!({ "status": "ok", "device_id": self.ctl.device_id_of(&id), "id": id })
            }
            Mgmt::Remove(id) => {
                info!(id, "Removing thermostat {id}, as asked through homeCore; its switch is turned off first if it runs it");
                // Its switch off first (if it runs it), then the file.
                let ran = self.ctl.remove(&id);
                self.flush().await;
                match config::remove_entry(&self.config_path, &id) {
                    Ok(in_file) if ran || in_file => json!({ "status": "ok", "id": id }),
                    Ok(_) => err(format!("no thermostat \"{id}\"")),
                    Err(e) => err(format!("couldn't write the settings file: {e}")),
                }
            }
            Mgmt::FixEntry {
                index,
                id,
                setpoint,
            } => {
                match config::set_entry_setpoint(&self.config_path, index, id.as_deref(), setpoint)
                {
                    Ok(()) => {
                        info!(index, ?id, setpoint, "Set the target of thermostat entry {} ({}) to {setpoint} in the settings file, as asked through homeCore; homeCore restarts the plugin to use it", index + 1, id.as_deref().unwrap_or("no id"));
                        json!({ "status": "ok", "restarting": true })
                    }
                    Err(e) => err(e.to_string()),
                }
            }
            Mgmt::References(only) => {
                let mut references = self.ctl.references(only.as_deref());
                references.extend(self.not_running(only.as_deref()).into_iter().map(
                    |(place, device_id)| {
                        let mut r = place;
                        r["device_id"] = json!(device_id);
                        r
                    },
                ));
                json!({ "status": "ok", "references": references })
            }
            Mgmt::ReplaceReference {
                from,
                to,
                to_device,
                from_exists,
                dry_run,
                allowed,
            } => {
                if !allowed {
                    warn!(from, to, "Refused to use {to} in place of {from} in the thermostats: whoever asked may not command devices (`devices:command`), which choosing a thermostat's sensors and switch takes. Nothing was changed");
                    return err(
                        "choosing a thermostat's sensors and switch takes `devices:command`,                          which whoever asked does not hold"
                            .into(),
                    );
                }
                if !to_device.is_object() {
                    return err(
                        "replace_device_reference needs `to_device`, the new device as homeCore                          knows it: without it nothing says it is a sensor or a switch"
                            .into(),
                    );
                }
                let mut places =
                    self.ctl
                        .replace_reference(&from, from_exists, &to, &to_device, dry_run, now);
                // A thermostat that does not run is only in the settings
                // file, which changing would restart every thermostat.
                let only = [from.clone()];
                for (mut place, _) in self.not_running(Some(&only)) {
                    place["result"] = json!("refused");
                    place["reason"] = json!(
                        "this thermostat is not running because its settings have a problem:                          fix that on the Thermostats page, then replace the device again"
                    );
                    places.push(place);
                }
                json!({ "status": "ok", "places": places })
            }
        }
    }

    /// The devices named by the thermostats in the settings file that do not
    /// run, as places (without a result) with the device each names.
    fn not_running(&self, only: Option<&[String]>) -> Vec<(Value, String)> {
        let wanted = |id: &str| only.is_none_or(|ids| ids.iter().any(|x| x == id));
        let mut out = Vec::new();
        for s in self.ctl.skipped() {
            let named = match config::named_in_file(&self.config_path, s.index) {
                Ok(Some(n)) => n,
                Ok(None) => continue,
                Err(e) => {
                    warn!(error = %e, "Could not read which devices the thermostat that is not running ({}) names: {e}. It is left out of what homeCore is told; asked again the next time", s.called());
                    continue;
                }
            };
            let key = s.id.clone().unwrap_or_else(|| format!("entry{}", s.index));
            let called = s.called();
            for sensor in named.sensors.iter().filter(|x| wanted(x)) {
                out.push((
                    json!({
                        "id": format!("{key}:sensor"),
                        "where": format!("{called} (not running), sensor"),
                    }),
                    sensor.clone(),
                ));
            }
            if !named.switch.is_empty() && wanted(&named.switch) {
                out.push((
                    json!({
                        "id": format!("{key}:switch"),
                        "where": format!("{called} (not running), switch"),
                    }),
                    named.switch.clone(),
                ));
            }
        }
        out
    }

    /// Do what the controller decided, in order.
    async fn flush(&mut self) {
        for e in self.ctl.take_effects() {
            self.apply(e).await;
        }
    }

    async fn apply(&mut self, e: Effect) {
        // What to do if it fails: nothing is let go silently.
        let on_fail = match &e {
            Effect::PublishState { device_id, .. } => Failed::Unsent(device_id.clone(), true),
            Effect::Alerts { device_id, .. } => Failed::Unsent(device_id.clone(), false),
            Effect::Register(_) | Effect::PluginAlerts(_) | Effect::PersistLearned(_) => {
                Failed::Retry(e.clone())
            }
            _ => Failed::Logged,
        };
        // A newer one supersedes one waiting to be tried again: the plugin's
        // alerts are the whole list, learned state is merged by top-level key.
        match &e {
            Effect::PluginAlerts(_) => self.retry.retain(|x| !matches!(x, Effect::PluginAlerts(_))),
            Effect::PersistLearned(doc) => self.retry.retain(|x| match x {
                Effect::PersistLearned(old) => !same_keys(old, doc),
                _ => true,
            }),
            _ => {}
        }
        let what = describe(&e);
        let p = &self.publisher;
        let r: anyhow::Result<()> = match e {
            Effect::Register(entry) => {
                async {
                    let id = p.device_id(&entry.id)?;
                    p.register_device_full(&id, &entry.name, Some("thermostat"), None, None)
                        .await?;
                    // Retained: a client connecting later still knows what this
                    // device's attributes mean and which commands it takes.
                    crate::schema::publish(p, &id, entry.kind()).await?;
                    p.subscribe_commands(&id).await?;
                    p.publish_availability(&id, true).await
                }
                .await
            }
            Effect::Unregister(device_id) => {
                p.unregister_device(p.plugin_id(), &device_id).await
            }
            Effect::Reconcile(live) => p
                .reconcile_devices(live.into_iter().collect())
                .await
                .map(|r| {
                    if !r.stale_unregistered.is_empty() {
                        info!(gone = ?r.stale_unregistered, "Removed the devices of thermostats no longer in the settings: {}", r.stale_unregistered.join(", "));
                    }
                }),
            Effect::PublishState { device_id, state } => p.publish_state(&device_id, &state).await,
            // The switch is another plugin's device, whose command topic this
            // plugin may not publish to: through homeCore's API, on the
            // switcher's own task, in order.
            Effect::Command { actuator, payload } => {
                self.switcher.command(&actuator, payload);
                Ok(())
            }
            Effect::Alerts { device_id, alerts } => p.set_alerts(&device_id, &alerts).await,
            Effect::PluginAlerts(alerts) => p.set_plugin_alerts(&alerts).await,
            Effect::Notices(mut n) => {
                // The switcher's notice stands until the switcher clears it.
                n.extend(self.switcher.notice());
                self.notices.set(n);
                Ok(())
            }
            Effect::Subscribe(id) => {
                self.subscribe(&id).await;
                Ok(())
            }
            Effect::Unsubscribe(id) => {
                // All three are tried; the first failure is said.
                let state = p.unsubscribe_state(&id).await;
                let schema = p.unsubscribe_schema(&id).await;
                let avail = p.unsubscribe_availability(&id).await;
                state.and(schema).and(avail)
            }
            Effect::UnsubscribeOwn(id) => p.unsubscribe_state(&id).await,
            Effect::CommandResult {
                device_id,
                operation,
                command_id,
                error,
            } => {
                // `cmd/result` first: homeCore then ignores this plugin's
                // older `plugin_command_result` events, which any plugin
                // could send.
                let mut said = match &error {
                    None => plugin_sdk_rs::CommandResult::ok(),
                    Some(e) => plugin_sdk_rs::CommandResult::failed(error_code(e), e.as_str()),
                };
                said.command_id = command_id.clone();
                if let Err(e) = p.publish_command_result(&device_id, &said).await {
                    warn!(device_id = %device_id, operation = %operation, error = %e, "Could not send the result of the {operation} command for {device_id}: {e}. The plugin_command_result event is still sent, so homeCore can learn it from that");
                }
                let mut payload = json!({
                    "plugin_id": p.plugin_id(),
                    "device_id": device_id,
                    "operation": operation,
                    "success": error.is_none(),
                });
                if let Some(e) = &error {
                    payload["error"] = json!(e);
                    payload["error_code"] = json!(error_code(e));
                }
                p.publish_event("plugin_command_result", &payload).await
            }
            Effect::PersistLearned(doc) => self.state_writer.persist(&doc).await,
        };
        if let Err(e) = r {
            match on_fail {
                Failed::Unsent(device_id, state) => {
                    warn!(device_id = %device_id, error = %e, "Could not {what} for {device_id} to the broker: {e}. Sent again within {} s", TICK.as_secs());
                    self.ctl.unsent(&device_id, state);
                }
                Failed::Retry(effect) => {
                    warn!(error = %e, "Could not {what}: {e}. Tried again within {} s", TICK.as_secs());
                    self.retry.push(effect);
                }
                Failed::Logged => warn!(error = %e, "Could not {what}: {e}. Not tried again"),
            }
        }
    }
}

/// What an effect does, for the log when it fails.
fn describe(e: &Effect) -> String {
    match e {
        Effect::Register(t) => format!("register thermostat {} ({}) with homeCore", t.name, t.id),
        Effect::Unregister(id) => format!("unregister the removed thermostat {id}"),
        Effect::Reconcile(_) => {
            "remove the devices of thermostats no longer in the settings".into()
        }
        Effect::PublishState { .. } => "send the thermostat's state".into(),
        Effect::Command { actuator, .. } => format!("send the command to switch {actuator}"),
        Effect::Alerts { .. } => "send the thermostat's alerts".into(),
        Effect::PluginAlerts(_) => "send the plugin's alerts".into(),
        Effect::Notices(_) => "set the plugin's notices".into(),
        Effect::Subscribe(id) => format!("subscribe to {id}"),
        Effect::Unsubscribe(id) => format!("unsubscribe from {id}, no longer used"),
        Effect::UnsubscribeOwn(id) => format!("unsubscribe from the retained state of {id}"),
        Effect::CommandResult {
            device_id,
            operation,
            ..
        } => {
            format!(
                "send the plugin_command_result event for the {operation} command to {device_id}"
            )
        }
        Effect::PersistLearned(_) => {
            "save the changes made at runtime to homeCore's learned state".into()
        }
    }
}

/// What a failed effect leads to.
enum Failed {
    /// The controller forgets it sent the thermostat's state (true) or alerts.
    Unsent(String, bool),
    /// Tried again on the next tick.
    Retry(Effect),
    /// Logged: a switch command is retried by the controller; the rest
    /// (subscriptions, results, notices) has nothing better to do.
    Logged,
}

/// Two learned-state writes that set the same top-level keys.
fn same_keys(a: &Value, b: &Value) -> bool {
    let keys = |v: &Value| {
        v.as_object()
            .map(|o| o.keys().cloned().collect::<Vec<_>>())
            .unwrap_or_default()
    };
    keys(a) == keys(b)
}

/// A refusal's kind, for `plugin_command_result`.
pub fn error_code(e: &str) -> &'static str {
    let l = e.to_ascii_lowercase();
    if l.contains("only cools") || l.contains("only heats") || l.contains("only runs") {
        "unsupported"
    } else if l.contains("didn't report") {
        "unreachable"
    } else if l.contains("no thermostat") || l.contains("unknown command") {
        "not_found"
    } else if l.contains("custom on/off")
        || l.contains("is a lock")
        || l.contains("can't switch")
        || l.contains("one of its sensors")
        || l.contains("isn't a sensor")
    {
        "forbidden"
    } else {
        "invalid_params"
    }
}

/// Read the config, for `main`: the plugin keeps going with whatever
/// thermostats can run.
pub fn load(path: &str) -> anyhow::Result<config::Loaded> {
    let loaded = Config::load(path)?;
    for s in &loaded.skipped {
        warn!(thermostat = %s.called(), problem = %s.problem, "Thermostat {} is left out, as its settings can't run: {}. The others run; fix it in the plugin's settings", s.called(), s.problem);
    }
    debug!(
        running = loaded.config.thermostats.len(),
        skipped = loaded.skipped.len(),
        "Config read"
    );
    Ok(loaded)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn management_actions_are_read() {
        assert!(matches!(
            Mgmt::of(&json!({"action": "recalculate_all", "force": true})),
            Some(Ok(Mgmt::RecalculateAll { force: true }))
        ));
        assert!(matches!(
            Mgmt::of(&json!({"action": "fix_entry", "index": 0, "setpoint": 20.0, "id": "a"})),
            Some(Ok(Mgmt::FixEntry { index: 0, .. }))
        ));
        assert!(Mgmt::of(&json!({"action": "fix_entry"})).unwrap().is_err());
        assert!(Mgmt::of(&json!({"action": "ping"})).is_none());
        for a in MGMT_ACTIONS {
            assert!(
                Mgmt::of(
                    &json!({"action": a, "config": {}, "id": "x", "index": 0, "setpoint": 1.0})
                )
                .is_some(),
                "{a}"
            );
        }
    }

    /// Replacing is open to whoever is signed in, so the plugin itself asks
    /// that the caller may command devices; without a caller nobody may.
    #[test]
    fn replacing_a_reference_is_allowed_by_the_callers_scopes() {
        let cmd = |scopes: Value| {
            json!({"action": "replace_device_reference", "from": "a.b", "to": "c.d",
                   "to_device": {}, "dry_run": true, "caller": {"scopes": scopes}})
        };
        let allowed = |v: Value| match Mgmt::of(&v) {
            Some(Ok(Mgmt::ReplaceReference { allowed, .. })) => allowed,
            _ => panic!("not read: {v}"),
        };
        assert!(allowed(cmd(json!(["devices:read", "devices:command"]))));
        assert!(!allowed(cmd(json!(["devices:read"]))));
        assert!(!allowed(
            json!({"action": "replace_device_reference", "from": "a.b", "to": "c.d"})
        ));
        assert!(Mgmt::of(
            &json!({"action": "replace_device_reference", "from": "a.b", "to": "a.b"})
        )
        .unwrap()
        .is_err());
        assert!(matches!(
            Mgmt::of(&json!({"action": "device_references", "device_ids": ["a.b"]})),
            Some(Ok(Mgmt::References(Some(ids)))) if ids == ["a.b"]
        ));
    }

    #[test]
    fn a_newer_learned_write_supersedes_by_key() {
        assert!(same_keys(
            &json!({"runtime": {}}),
            &json!({"runtime": {"a": 1}})
        ));
        assert!(!same_keys(
            &json!({"runtime": {}}),
            &json!({"thermostats": {}})
        ));
    }

    #[test]
    fn refusals_have_codes() {
        assert_eq!(
            error_code("An AC only cools: heat isn't one of its modes"),
            "unsupported"
        );
        assert_eq!(
            error_code("custom on/off payloads come from the config file only"),
            "forbidden"
        );
        assert_eq!(error_code("ghost didn't report a state"), "unreachable");
        assert_eq!(error_code("its target 68 looks like °F"), "invalid_params");
    }
}
