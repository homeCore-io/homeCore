//! The running plugin: read Mysa, publish what it says, apply commands.
//!
//! ## One read for every thermostat
//!
//! Each poll lists the account's thermostats and reads all their states in one
//! `POST /v1/state/batch`. What each one can do (`GET /v1/capabilities`) is
//! read when it is first seen and again every few hours, since hardware
//! doesn't change and Mysa limits requests per app and per customer.
//!
//! ## Notices are a set, not a log
//!
//! Each is raised while its condition holds and cleared when it stops: no
//! client id yet, not signed in, sign-in ending soon, a token Mysa won't take,
//! a permission missing, Mysa unreachable, told to wait, no thermostats.
//!
//! ## Waiting when told to
//!
//! A `429` or `503` carries `Retry-After`. Nothing is sent to Mysa until it has
//! passed, polls included.
//!
//! ## Reconcile is guarded
//!
//! A thermostat is only retired after a list call that succeeded. A failed
//! fetch says nothing about which thermostats exist.

use plugin_sdk_rs::types::PluginNotice;
use plugin_sdk_rs::{CommandResult, DevicePublisher, PluginNotices};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tracing::{debug, info, warn};

use crate::api::{ApiError, Capabilities, Device, MysaApi, State};
use crate::auth::Auth;
use crate::config::MysaSection;
use crate::device::{self, Now, Write};

pub const NOTICE_NOT_CONFIGURED: &str = "not_configured";
pub const NOTICE_NOT_LINKED: &str = "not_linked";
pub const NOTICE_RELINK_DUE: &str = "relink_due";
pub const NOTICE_AUTH_REJECTED: &str = "auth_rejected";
pub const NOTICE_SCOPE: &str = "missing_permission";
pub const NOTICE_UNREACHABLE: &str = "api_unreachable";
pub const NOTICE_RATE_LIMITED: &str = "rate_limited";
pub const NOTICE_NO_THERMOSTATS: &str = "no_thermostats";
pub const NOTICE_UNDESCRIBED: &str = "undescribed_thermostat";

/// How long after a write to read the thermostat back. Mysa answers `204`
/// once it accepts a change; the thermostat applies it shortly after.
const WRITE_SETTLE: Duration = Duration::from_millis(2000);

/// How often to read a thermostat's capabilities again.
const CAPABILITIES_TTL: chrono::Duration = chrono::Duration::hours(6);

/// The least time between two writes to one thermostat. Mysa asks clients not
/// to automate rapid changes, and limits writes more tightly than reads.
const WRITE_SPACING: Duration = Duration::from_millis(1500);

/// Writes allowed in any 60 seconds, across every thermostat. Mysa allows a
/// customer 15 writes a minute through one app (30 in all, 2026-11-01); this
/// stays under it, so a scene changing every thermostat at once is spread
/// over a minute rather than refused.
const WRITES_PER_MINUTE: usize = 12;

/// The account's writes in the last `window` (a minute).
struct WriteBudget {
    window: Duration,
    sent: Mutex<std::collections::VecDeque<tokio::time::Instant>>,
}

impl Default for WriteBudget {
    fn default() -> Self {
        Self {
            window: Duration::from_secs(60),
            sent: Mutex::default(),
        }
    }
}

impl WriteBudget {
    /// Wait until a write fits, then count it.
    async fn take(&self) {
        let minute = self.window;
        loop {
            let wait = {
                let mut sent = self.sent.lock().expect("budget mutex");
                let now = tokio::time::Instant::now();
                while sent
                    .front()
                    .is_some_and(|t| now.duration_since(*t) >= minute)
                {
                    sent.pop_front();
                }
                if sent.len() < WRITES_PER_MINUTE {
                    sent.push_back(now);
                    return;
                }
                minute - now.duration_since(*sent.front().expect("full"))
            };
            tokio::time::sleep(wait).await;
        }
    }
}

/// When Mysa sends no `Retry-After`.
const DEFAULT_WAIT: Duration = Duration::from_secs(60);

/// The longest wait taken from a `Retry-After`.
const MAX_WAIT: Duration = Duration::from_secs(24 * 3600);

#[derive(Debug, Clone, Default)]
struct Known {
    name: String,
    model: Option<String>,
    caps: Option<Capabilities>,
    caps_at: Option<chrono::DateTime<chrono::Utc>>,
    state: Option<State>,
    registered: bool,
    /// The capabilities its schema was last drawn from.
    schema_from: Option<Capabilities>,
    last_write: Option<std::time::Instant>,
    /// Mysa's last batch read had an error for it, or left it out.
    unreadable: bool,
}

impl Known {
    /// What has to be sent for what Mysa describes now: `(register, schema)`.
    /// The schema again whenever the capabilities it was drawn from change,
    /// as they do when Mysa first describes a thermostat it didn't.
    fn due(&mut self) -> (bool, bool) {
        let first = !self.registered && self.caps.is_some();
        if first {
            self.registered = true;
        }
        let schema = self.caps.is_some() && self.schema_from != self.caps;
        if schema {
            self.schema_from = self.caps.clone();
        }
        (first, schema)
    }
}

pub struct Runtime {
    pub api: MysaApi,
    pub auth: Arc<Auth>,
    pub publisher: DevicePublisher,
    pub notices: PluginNotices,
    pub area: Option<String>,
    pub only_devices: Vec<String>,
    /// Mysa id → what is known about it.
    known: Mutex<HashMap<String, Known>>,
    /// Nothing goes to Mysa before this.
    wait_until: Mutex<Option<std::time::Instant>>,
    writes: WriteBudget,
}

impl Runtime {
    pub fn new(
        api: MysaApi,
        auth: Arc<Auth>,
        publisher: DevicePublisher,
        notices: PluginNotices,
        cfg: &MysaSection,
    ) -> Self {
        Self {
            api,
            auth,
            publisher,
            notices,
            area: cfg.area.clone(),
            only_devices: cfg
                .only_devices
                .iter()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect(),
            known: Mutex::new(HashMap::new()),
            wait_until: Mutex::new(None),
            writes: WriteBudget::default(),
        }
    }

    fn wanted(&self, id: &str) -> bool {
        self.only_devices.is_empty() || self.only_devices.iter().any(|d| d == id)
    }

    /// The device id for a Mysa id: `mysa.<id>`. `None` for an id that makes
    /// no valid local id.
    fn device_id(&self, mysa_id: &str) -> Option<String> {
        let local = device::local_id(mysa_id)?;
        self.publisher.device_id(&local).ok()
    }

    fn mysa_id_for(&self, device_id: &str) -> Option<String> {
        let guard = self.known.lock().expect("known mutex");
        guard
            .keys()
            .find(|id| self.device_id(id).as_deref() == Some(device_id))
            .cloned()
    }

    /// Whether Mysa asked this plugin to wait, and for how long still.
    fn waiting(&self) -> Option<Duration> {
        let guard = self.wait_until.lock().expect("wait mutex");
        guard.and_then(|t| t.checked_duration_since(std::time::Instant::now()))
    }

    fn wait_for(&self, d: Option<Duration>) {
        // Capped: a day away is as good as never, and an instant past what
        // the clock can hold would panic the poll loop.
        let d = d.unwrap_or(DEFAULT_WAIT).min(MAX_WAIT);
        *self.wait_until.lock().expect("wait mutex") = Some(std::time::Instant::now() + d);
    }

    /// One call to Mysa with a fresh token; on a `401`, renew once and try
    /// again, as Mysa's docs say.
    async fn call<T, F, Fut>(&self, f: F) -> Result<T, CallError>
    where
        F: Fn(String) -> Fut,
        Fut: Future<Output = Result<T, ApiError>>,
    {
        if let Some(left) = self.waiting() {
            return Err(CallError::Waiting(left));
        }
        let bearer = self.auth.bearer().await.map_err(CallError::Token)?;
        match f(bearer).await {
            Err(ApiError::Unauthorized) => {
                self.auth.renew_next();
                let bearer = self.auth.bearer().await.map_err(CallError::Token)?;
                f(bearer).await.map_err(CallError::Api)
            }
            other => other.map_err(CallError::Api),
        }
    }

    /// One poll: list, read every state, publish, reconcile.
    pub async fn poll(&self) {
        if !self.auth.is_configured() {
            self.notices.raise(
                PluginNotice::warning(
                    NOTICE_NOT_CONFIGURED,
                    "This plugin has no Mysa client id, so it can't sign in.",
                )
                .with_remedy(
                    "Update the plugin. If Mysa issued you a client of your own, enter its \
                     id in the settings below.",
                ),
            );
            return;
        }
        self.notices.clear(NOTICE_NOT_CONFIGURED);
        if !self.auth.is_linked() {
            self.not_linked("Not signed in to Mysa, so no thermostats are published.");
            return;
        }

        let devices = match self
            .call(|b| async move { self.api.devices(&b).await })
            .await
        {
            Ok(list) => list,
            Err(e) => return self.raise_for(&e),
        };
        self.clear_transport_notices();
        self.notices.clear(NOTICE_NOT_LINKED);

        // Mysa ends a sign-in 30 days after it was made, used or not.
        match self.auth.relink_due() {
            Some(due) if self.auth.relink_soon(chrono::Utc::now()) => self.notices.raise(
                PluginNotice::warning(
                    NOTICE_RELINK_DUE,
                    format!(
                        "Mysa ends this sign-in on {}, after which no thermostats are published.",
                        due.format("%B %-d")
                    ),
                )
                .with_remedy(
                    "Use \"Link Mysa account\" on this page before then. It takes a minute and \
                     starts another 30 days.",
                ),
            ),
            _ => self.notices.clear(NOTICE_RELINK_DUE),
        }

        let wanted: Vec<&Device> = devices.iter().filter(|d| self.wanted(&d.id)).collect();
        if wanted.is_empty() {
            self.notices.raise(
                PluginNotice::warning(
                    NOTICE_NO_THERMOSTATS,
                    if devices.is_empty() {
                        "This Mysa account shared no thermostats with homeCore."
                    } else {
                        "No thermostats match the device ids this plugin is configured for."
                    },
                )
                .with_remedy(
                    "Sign in again and share the thermostats on Mysa's consent page, or empty \
                     \"Only these Mysa device ids\".",
                ),
            );
        } else {
            self.notices.clear(NOTICE_NO_THERMOSTATS);
        }

        // What each can do: first time seen, then every few hours.
        let now = chrono::Utc::now();
        for d in &wanted {
            let stale = {
                let guard = self.known.lock().expect("known mutex");
                guard
                    .get(&d.id)
                    .and_then(|k| k.caps_at)
                    .is_none_or(|at| now - at > CAPABILITIES_TTL)
            };
            if stale {
                let id = d.id.clone();
                match self
                    .call(|b| {
                        let id = id.clone();
                        async move { self.api.capabilities(&b, &id).await }
                    })
                    .await
                {
                    Ok(caps) => {
                        // What Mysa allows, for checking against its app.
                        for (mode, m) in
                            [("heat", &caps.climate.heat), ("cool", &caps.climate.cool)]
                        {
                            if let Some(sp) = m
                                .as_ref()
                                .and_then(|m| m.setpoint.as_ref().or(m.heat_setpoint.as_ref()))
                            {
                                debug!(
                                    device = %d.id,
                                    mode,
                                    controllable = sp.user_controllable,
                                    values = ?sp.values,
                                    "Mysa's setpoints"
                                );
                            }
                        }
                        let mut guard = self.known.lock().expect("known mutex");
                        let k = guard.entry(d.id.clone()).or_default();
                        k.caps = Some(caps);
                        k.caps_at = Some(now);
                    }
                    Err(e) => {
                        warn!(
                            device = %d.id,
                            name = %d.name,
                            error = %e,
                            "Couldn't read what the Mysa thermostat {} ({}) can do: {e}. {}",
                            d.name,
                            d.id,
                            if matches!(e, CallError::Waiting(_)) {
                                "The rest of this poll is skipped; the next poll tries again"
                            } else {
                                "It stays read-only or keeps its last known controls; the next poll tries again"
                            }
                        );
                        if matches!(e, CallError::Waiting(_)) {
                            return;
                        }
                    }
                }
            }
        }

        let ids: Vec<String> = wanted.iter().map(|d| d.id.clone()).collect();
        let states = if ids.is_empty() {
            HashMap::new()
        } else {
            match self
                .call(|b| {
                    let ids = ids.clone();
                    async move { self.api.states(&b, &ids).await }
                })
                .await
            {
                Ok(s) => s,
                Err(e) => return self.raise_for(&e),
            }
        };

        let mut undescribed = Vec::new();
        for d in &wanted {
            let state = states.get(&d.id);
            let unread = match state {
                None => Some("Mysa's batch read left it out".to_string()),
                Some(s) => s.error.clone(),
            };
            if let Some(why) = &unread {
                self.unreadable(d, why).await;
            } else if let Some(k) = self.known.lock().expect("known mutex").get_mut(&d.id) {
                if k.unreadable {
                    info!(
                        device = %d.id,
                        name = %d.name,
                        "Mysa reads the thermostat {} ({}) again after failing to; it is shown online with fresh readings",
                        d.name,
                        d.id
                    );
                }
                k.unreadable = false;
            }
            match self
                .publish(d, state.filter(|_| unread.is_none()), None)
                .await
            {
                Ok(described) => {
                    if !described {
                        undescribed.push(if d.name.is_empty() {
                            d.id.clone()
                        } else {
                            d.name.clone()
                        });
                    }
                }
                Err(e) => warn!(
                    device = %d.id,
                    name = %d.name,
                    error = %e,
                    "Could not register or publish the Mysa thermostat {} ({}) to homeCore: {e}. The next poll tries again",
                    d.name,
                    d.id
                ),
            }
        }
        if undescribed.is_empty() {
            self.notices.clear(NOTICE_UNDESCRIBED);
        } else {
            self.notices.raise(
                PluginNotice::warning(
                    NOTICE_UNDESCRIBED,
                    format!(
                        "Mysa doesn't describe what {} can do yet, so it is shown read-only.",
                        undescribed.join(", ")
                    ),
                )
                .with_remedy(
                    "This usually clears once the thermostat has reported to Mysa. If it \
                     doesn't, it's a model Mysa's API doesn't describe yet.",
                ),
            );
        }

        let live: HashSet<String> = wanted
            .iter()
            .filter_map(|d| self.device_id(&d.id))
            .collect();
        match self.publisher.reconcile_devices(live).await {
            Ok(report) => {
                for id in &report.stale_unregistered {
                    info!(
                        device_id = %id,
                        "Removed {id} from homeCore: the linked Mysa account no longer lists it, or it is no longer among the chosen device ids"
                    );
                }
            }
            Err(e) => warn!(
                error = %e,
                "Could not remove thermostats the Mysa account no longer lists from homeCore: {e}. They stay until the next poll tries again"
            ),
        }
        let seen: HashSet<&str> = wanted.iter().map(|d| d.id.as_str()).collect();
        self.known
            .lock()
            .expect("known mutex")
            .retain(|id, _| seen.contains(id.as_str()));
    }

    /// Mysa couldn't read a thermostat this time: said at warn when it starts,
    /// and the thermostat shown offline rather than online with its last
    /// readings. The next good read publishes it, and its availability, again.
    async fn unreadable(&self, d: &Device, why: &str) {
        let (registered, first) = {
            let mut guard = self.known.lock().expect("known mutex");
            let k = guard.entry(d.id.clone()).or_default();
            let first = !k.unreadable;
            k.unreadable = true;
            (k.registered, first)
        };
        if first {
            warn!(
                device = %d.id,
                name = %d.name,
                error = why,
                "Mysa couldn't read the thermostat {} ({}): {why}. It is shown offline until a poll reads it again",
                d.name,
                d.id
            );
        } else {
            debug!(device = %d.id, error = why, "Mysa still can't read this thermostat");
        }
        if !registered {
            return;
        }
        if let Some(device_id) = self.device_id(&d.id) {
            if let Err(e) = self.publisher.set_available(&device_id, false).await {
                warn!(
                    device_id,
                    error = %e,
                    "Could not mark {device_id} offline in homeCore after Mysa failed to read it: {e}. It may show its last readings as current; the next poll tries again"
                );
            }
        }
    }

    /// Register (once), then publish state and availability. Returns whether
    /// Mysa describes the thermostat's controls.
    async fn publish(
        &self,
        d: &Device,
        state: Option<&State>,
        caused_by: Option<&Value>,
    ) -> anyhow::Result<bool> {
        let device_id = self
            .device_id(&d.id)
            .ok_or_else(|| anyhow::anyhow!("Mysa id {:?} makes no device id", d.id))?;
        let name = if d.name.trim().is_empty() {
            format!("Mysa {}", d.model.as_deref().unwrap_or(&d.id))
        } else {
            d.name.clone()
        };
        let (caps, first_time) = {
            let mut guard = self.known.lock().expect("known mutex");
            let k = guard.entry(d.id.clone()).or_default();
            k.name = name.clone();
            k.model = d.model.clone();
            if let Some(s) = state {
                k.state = Some(s.clone());
            }
            let due = k.due();
            (k.caps.clone(), due)
        };
        let (first_time, schema_due) = first_time;
        let Some(caps) = caps else {
            // Not drawn until it's known what it can do.
            return Ok(true);
        };

        if first_time {
            self.publisher
                .register_device_full(
                    &device_id,
                    &name,
                    Some("thermostat"),
                    self.area.as_deref(),
                    None,
                )
                .await?;
            self.publisher.subscribe_commands(&device_id).await?;
            info!(
                device_id = %device_id,
                name = %name,
                "Registered the Mysa thermostat {name} as {device_id} in homeCore and subscribed to its commands"
            );
        }
        if schema_due {
            self.publisher
                .register_device_schema(&device_id, &device::device_schema(&caps))
                .await?;
        }

        if let Some(s) = state {
            let payload = device::state_payload(s, &caps, d.model.as_deref());
            match caused_by {
                Some(cmd) => {
                    self.publisher
                        .publish_state_for_command(
                            &device_id,
                            &payload,
                            cmd,
                            self.publisher.plugin_id(),
                        )
                        .await?
                }
                None => self.publisher.publish_state(&device_id, &payload).await?,
            }
            self.publisher
                .set_available(&device_id, s.connected)
                .await?;
        }
        Ok(caps.published)
    }

    /// Apply one command to one thermostat, and say how it went on
    /// `cmd/result`: refused with why, or done. Returns what it said.
    #[cfg(test)]
    pub async fn apply(&self, device_id: &str, payload: &Value) -> CommandResult {
        let id = plugin_sdk_rs::command_id(payload).map(str::to_string);
        self.apply_merged(device_id, payload, &[id]).await
    }

    /// [`Self::apply`] for `commands` commands merged into one: each is
    /// answered with how the merged one went, since core holds each for its
    /// own result.
    pub async fn apply_merged(
        &self,
        device_id: &str,
        payload: &Value,
        commands: &[Option<String>],
    ) -> CommandResult {
        let answer = |said: &CommandResult, id: &Option<String>| CommandResult {
            command_id: id.clone(),
            ..said.clone()
        };
        let said = match self.carry_out(device_id, payload).await {
            Ok(read_back) => {
                // Said before the read-back's state, which carries the
                // command's correlation id: a result naming no command,
                // sent after it, would settle the next one instead.
                for id in commands {
                    self.say(device_id, answer(&CommandResult::ok(), id)).await;
                }
                if let Some((d, s)) = read_back {
                    if let Err(e) = self.publish(&d, Some(&s), Some(payload)).await {
                        warn!(
                            device_id,
                            error = %e,
                            "Mysa took the command for {device_id}, but publishing the thermostat's new state to homeCore failed: {e}. The next poll publishes it"
                        );
                    }
                }
                return CommandResult::ok();
            }
            Err(said) => said,
        };
        for id in commands {
            self.say(device_id, answer(&said, id)).await;
        }
        said
    }

    async fn say(&self, device_id: &str, said: CommandResult) {
        if let Err(e) = self
            .publisher
            .publish_command_result(device_id, &said)
            .await
        {
            warn!(
                device_id,
                error = %e,
                "Couldn't tell homeCore how the command for {device_id} went ({}): {e}. homeCore counts the command as unconfirmed unless the device's state shows the change",
                said.code.as_deref().unwrap_or("ok")
            );
        }
    }

    /// The writes a command means, sent; then the thermostat read back, when
    /// it answers.
    async fn carry_out(
        &self,
        device_id: &str,
        payload: &Value,
    ) -> Result<Option<(Device, State)>, CommandResult> {
        let Some(id) = self.mysa_id_for(device_id) else {
            warn!(
                device_id,
                "Refused a command for {device_id}: it isn't a thermostat on the linked Mysa account (any more), so nothing was sent"
            );
            return Err(CommandResult::failed(
                "unknown_device",
                "This thermostat isn't on the linked Mysa account any more, so nothing was sent.",
            ));
        };
        let (caps, state, model, name, last_write) = {
            let guard = self.known.lock().expect("known mutex");
            let k = guard.get(&id).cloned().unwrap_or_default();
            (k.caps, k.state, k.model, k.name, k.last_write)
        };
        let Some(caps) = caps else {
            warn!(
                device_id,
                name = %name,
                "Refused a command for {name} ({device_id}): Mysa hasn't said yet what this thermostat can do, so nothing was sent. The next poll asks again; send it after that"
            );
            return Err(CommandResult::failed(
                "not_ready",
                "Mysa hasn't said yet what this thermostat can do, so nothing was sent. \
                 Try again in a minute.",
            ));
        };
        let writes = match device::interpret(
            payload,
            &caps,
            Now {
                state: state.as_ref(),
            },
        ) {
            Ok(w) => w,
            Err(rejection) => {
                warn!(
                    device_id,
                    name = %name,
                    %rejection,
                    "Refused a command for {name} ({device_id}): {rejection}. Nothing was sent to Mysa"
                );
                return Err(CommandResult::failed(
                    "rejected",
                    format!("Not sent: {rejection}."),
                ));
            }
        };

        // Space writes to one thermostat out; Mysa limits writes tightly.
        if let Some(at) = last_write {
            if let Some(left) = WRITE_SPACING.checked_sub(at.elapsed()) {
                tokio::time::sleep(left).await;
            }
        }

        for w in &writes {
            self.writes.take().await;
            let id2 = id.clone();
            let result = self
                .call(|b| {
                    let id = id2.clone();
                    let w = w.clone();
                    async move { self.send(&b, &id, &w).await }
                })
                .await;
            if let Some(k) = self.known.lock().expect("known mutex").get_mut(&id) {
                k.last_write = Some(std::time::Instant::now());
            }
            if let Err(e) = result {
                warn!(
                    device_id,
                    name = %name,
                    write = ?w,
                    error = %e,
                    "Mysa didn't take the write {w:?} for {name} ({device_id}): {e}. The thermostat keeps its old setting; the command is reported failed and not retried"
                );
                self.raise_for(&e);
                // No state publish: the thermostat still does the old thing.
                let code = match &e {
                    CallError::Waiting(_) | CallError::Api(ApiError::RateLimited { .. }) => {
                        "rate_limited"
                    }
                    CallError::Token(_) => "not_signed_in",
                    CallError::Api(ApiError::Transport(_)) => "unreachable",
                    CallError::Api(_) => "refused",
                };
                return Err(CommandResult::failed(
                    code,
                    format!("Mysa didn't take it: {e}."),
                ));
            }
        }
        self.clear_transport_notices();

        // Read back what the thermostat now reports, rather than echoing.
        tokio::time::sleep(WRITE_SETTLE).await;
        let id2 = id.clone();
        match self
            .call(|b| {
                let id = id2.clone();
                async move { self.api.state(&b, &id).await }
            })
            .await
        {
            Ok(s) => Ok(Some((
                Device {
                    id: id.clone(),
                    name,
                    model,
                    ..Default::default()
                },
                s,
            ))),
            // The write was taken; only the read-back failed. The next poll
            // publishes the truth.
            Err(e) => {
                warn!(
                    device_id,
                    name = %name,
                    error = %e,
                    "Mysa took the command for {name} ({device_id}), but reading the thermostat back failed: {e}. The next poll publishes its state"
                );
                Ok(None)
            }
        }
    }

    async fn send(&self, bearer: &str, id: &str, w: &Write) -> Result<(), ApiError> {
        match w {
            Write::Mode(m) => self.api.set_mode(bearer, id, m).await,
            Write::Heat(c) => self.api.set_heat(bearer, id, *c).await,
            Write::Cool(c) => self.api.set_cool(bearer, id, *c).await,
            Write::Auto(t) => self.api.set_auto(bearer, id, t).await,
            Write::Fan { mode, speed } => self.api.set_fan(bearer, id, mode, *speed).await,
            Write::Lockout(l) => self.api.set_lockout(bearer, id, *l).await,
            Write::Brightness { active, idle } => {
                self.api.set_brightness(bearer, id, *active, *idle).await
            }
            Write::Swing { axis, position } => {
                self.api.set_swing(bearer, id, axis, *position).await
            }
            Write::Hold => self.api.hold(bearer, id).await,
            Write::Resume => self.api.resume(bearer, id).await,
        }
    }

    /// Turn a failure into the notice that names it.
    fn raise_for(&self, e: &CallError) {
        match e {
            CallError::Waiting(left) => {
                debug!(seconds = left.as_secs(), "Waiting, as Mysa asked");
            }
            CallError::Token(err) => {
                if self.auth.is_linked() {
                    self.notices.raise(
                        PluginNotice::error(
                            NOTICE_UNREACHABLE,
                            format!("Couldn't renew the Mysa sign-in: {err}"),
                        )
                        .with_remedy("Check this machine's internet connection."),
                    );
                } else {
                    self.not_linked("Mysa ended the sign-in, so no thermostats are published.");
                }
            }
            CallError::Api(ApiError::Unauthorized) => self.notices.raise(
                PluginNotice::error(NOTICE_AUTH_REJECTED, "Mysa rejected this plugin's sign-in.")
                    .with_remedy("Use \"Link Mysa account\" on this page to sign in again."),
            ),
            CallError::Api(ApiError::InsufficientScope) => self.notices.raise(
                PluginNotice::error(
                    NOTICE_SCOPE,
                    "The Mysa sign-in doesn't allow something this plugin asked for.",
                )
                .with_remedy(
                    "Sign in again with \"Link Mysa account\" and approve everything on Mysa's \
                     consent page.",
                ),
            ),
            CallError::Api(ApiError::RateLimited { retry_after }) => {
                self.wait_for(*retry_after);
                let secs = retry_after.unwrap_or(DEFAULT_WAIT).as_secs();
                self.notices.raise(
                    PluginNotice::warning(
                        NOTICE_RATE_LIMITED,
                        format!("Mysa asked this plugin to wait. Trying again in about {secs} s."),
                    )
                    .with_remedy("Increase \"Check every\" on this page if it keeps happening."),
                );
            }
            CallError::Api(ApiError::Transport(msg)) => self.notices.raise(
                PluginNotice::error(NOTICE_UNREACHABLE, format!("Can't reach Mysa: {msg}"))
                    .with_remedy("Check this machine's internet connection."),
            ),
            CallError::Api(ApiError::InvalidRequest) | CallError::Api(ApiError::NotFound) => {
                // About one command or one thermostat, not the plugin as a whole.
                warn!(
                    error = %e,
                    "Mysa refused a request as invalid or about something it doesn't know: {e}. No notice is raised because it concerns one thermostat or command; the next poll or command tries again"
                );
            }
            CallError::Api(ApiError::Api { status, code }) => self.notices.raise(
                PluginNotice::error(
                    NOTICE_UNREACHABLE,
                    format!("Mysa answered {status} ({code})."),
                )
                .with_remedy("Usually passing; the next check tries again."),
            ),
        }
    }

    fn clear_transport_notices(&self) {
        for n in [
            NOTICE_UNREACHABLE,
            NOTICE_RATE_LIMITED,
            NOTICE_AUTH_REJECTED,
            NOTICE_SCOPE,
        ] {
            self.notices.clear(n);
        }
    }

    fn not_linked(&self, message: &str) {
        self.notices.clear(NOTICE_RELINK_DUE);
        self.notices.raise(
            PluginNotice::warning(NOTICE_NOT_LINKED, message)
                .with_remedy("Use \"Link Mysa account\" on this page."),
        );
    }

    /// A snapshot for the `status` action, which the plugin's page reads.
    pub fn status(&self) -> Value {
        let guard = self.known.lock().expect("known mutex");
        let mut thermostats: Vec<Value> = guard
            .iter()
            .map(|(id, k)| {
                serde_json::json!({
                    "device_id": self.device_id(id),
                    "mysa_id": id,
                    "name": k.name,
                    "model": k.model,
                    "connected": k.state.as_ref().map(|s| s.connected && !k.unreadable),
                    "unreadable": k.unreadable,
                    "described": k.caps.as_ref().map(|c| c.published),
                })
            })
            .collect();
        thermostats.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
        serde_json::json!({
            "configured": self.auth.is_configured(),
            "relay_ready": self.auth.relay_ready(),
            "linked": self.auth.is_linked(),
            "own_client": self.auth.uses_own_client(),
            "linked_at": self.auth.linked_at().map(|t| t.to_rfc3339()),
            "relink_due": self.auth.relink_due().map(|t| t.to_rfc3339()),
            "token_expires_in_secs": self.auth.expires_in().map(|d| d.num_seconds()),
            "waiting_secs": self.waiting().map(|d| d.as_secs()),
            "thermostats": thermostats,
        })
    }
}

/// Why a call to Mysa didn't happen or didn't work.
#[derive(Debug, thiserror::Error)]
pub enum CallError {
    #[error("waiting {0:?} as Mysa asked")]
    Waiting(Duration),
    #[error("no usable token: {0}")]
    Token(anyhow::Error),
    #[error(transparent)]
    Api(ApiError),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_rate_limit_stops_everything_until_retry_after() {
        let (api, http) = MysaApi::new(Some("http://127.0.0.1:9")).unwrap();
        let auth = Arc::new(Auth::new(
            &crate::auth::AuthSettings {
                client_id: Some("c".into()),
                ..Default::default()
            },
            http,
            plugin_sdk_rs::PluginStateWriter::test_instance("plugin.mysa"),
        ));
        let rt = Runtime {
            api,
            auth,
            publisher: DevicePublisher::test_instance("plugin.mysa"),
            notices: PluginNotices::test_instance(),
            area: None,
            only_devices: vec![],
            known: Mutex::new(HashMap::new()),
            wait_until: Mutex::new(None),
            writes: WriteBudget::default(),
        };
        assert!(rt.waiting().is_none());
        rt.raise_for(&CallError::Api(ApiError::RateLimited {
            retry_after: Some(Duration::from_secs(30)),
        }));
        let left = rt.waiting().unwrap();
        assert!(left > Duration::from_secs(25) && left <= Duration::from_secs(30));
    }

    /// A `Retry-After` no clock can add (a broken proxy, a misread date) must
    /// not panic the poll loop, which would stop every reading for good.
    #[test]
    fn an_absurd_retry_after_waits_but_does_not_panic() {
        let (api, http) = MysaApi::new(Some("http://127.0.0.1:9")).unwrap();
        let rt = Runtime {
            api,
            auth: Arc::new(Auth::new(
                &Default::default(),
                http,
                plugin_sdk_rs::PluginStateWriter::test_instance("plugin.mysa"),
            )),
            publisher: DevicePublisher::test_instance("plugin.mysa"),
            notices: PluginNotices::test_instance(),
            area: None,
            only_devices: vec![],
            known: Mutex::new(HashMap::new()),
            wait_until: Mutex::new(None),
            writes: WriteBudget::default(),
        };
        rt.raise_for(&CallError::Api(ApiError::RateLimited {
            retry_after: Some(Duration::from_secs(u64::MAX)),
        }));
        assert!(rt.waiting().is_some());
    }

    /// A thermostat Mysa didn't describe yet is registered read-only. When
    /// Mysa describes it (the capabilities read every six hours), its schema
    /// has to be sent again, or it stays read-only until a restart while the
    /// "undescribed" notice says it is fine.
    #[test]
    fn a_schema_follows_what_mysa_describes() {
        let mut k = Known {
            caps: Some(Capabilities::default()),
            ..Known::default()
        };
        assert_eq!(k.due(), (true, true), "first: register and describe");
        assert_eq!(k.due(), (false, false), "nothing new");
        k.caps =
            Some(serde_json::from_str(&crate::api::fixtures::baseboard_capabilities()).unwrap());
        assert_eq!(k.due(), (false, true), "described now: the schema again");
        assert_eq!(k.due(), (false, false));
        let mut unknown = Known::default();
        assert_eq!(unknown.due(), (false, false), "nothing to say yet");
    }

    /// A runtime signed in, talking to `base` for both sign-in and the API.
    fn signed_in_at(base: &str) -> Runtime {
        let (api, http) = MysaApi::new(Some(base)).unwrap();
        let auth = Arc::new(Auth::new(
            &crate::auth::AuthSettings {
                client_id: Some("c".into()),
                identity_base: Some(base.into()),
                ..Default::default()
            },
            http,
            plugin_sdk_rs::PluginStateWriter::test_instance("plugin.mysa"),
        ));
        auth.set_tokens(crate::auth::Tokens {
            access_token: Some("a".into()),
            expires_at: Some(chrono::Utc::now() + chrono::Duration::hours(1)),
            refresh_token: Some("r".into()),
            ..Default::default()
        });
        Runtime {
            api,
            auth,
            publisher: DevicePublisher::test_instance("plugin.mysa"),
            notices: PluginNotices::test_instance(),
            area: None,
            only_devices: vec![],
            known: Mutex::new(HashMap::new()),
            wait_until: Mutex::new(None),
            writes: WriteBudget::default(),
        }
    }

    fn with_baseboard(rt: &Runtime) {
        rt.known.lock().unwrap().insert(
            "bb-1".into(),
            Known {
                name: "Living Room".into(),
                caps: Some(
                    serde_json::from_str(&crate::api::fixtures::baseboard_capabilities()).unwrap(),
                ),
                state: Some(serde_json::from_str(crate::api::fixtures::BASEBOARD_STATE).unwrap()),
                registered: true,
                ..Known::default()
            },
        );
    }

    /// A batch entry with an error, or none at all, left the thermostat
    /// online with its old readings and a debug line. It is now unreadable
    /// (offline) until Mysa reads it again.
    #[tokio::test]
    async fn a_thermostat_mysa_cannot_read_is_not_left_online() {
        let devices =
            r#"{"devices":[{"id":"bb-1","name":"Living Room","model":"BB-V2-0"}],"total":1}"#;
        let fake = crate::fake::serve(vec![
            (200, devices),
            (200, r#"{"bb-1":{"error":"device_unreachable"}}"#),
            (200, devices),
            (200, r#"{}"#),
            (200, devices),
            (
                200,
                &format!(r#"{{"bb-1":{}}}"#, crate::api::fixtures::BASEBOARD_STATE),
            ),
        ])
        .await;
        let rt = signed_in_at(&fake.base);
        with_baseboard(&rt);
        rt.known.lock().unwrap().get_mut("bb-1").unwrap().caps_at = Some(chrono::Utc::now());
        let unreadable = |rt: &Runtime| rt.known.lock().unwrap()["bb-1"].unreadable;

        rt.poll().await;
        assert!(unreadable(&rt), "an error in the batch");
        assert_eq!(rt.status()["thermostats"][0]["connected"], false);
        rt.poll().await;
        assert!(unreadable(&rt), "left out of the batch");
        rt.poll().await;
        assert!(!unreadable(&rt), "read again");
        assert_eq!(fake.seen().len(), 6, "{:?}", fake.seen());
    }

    /// Every command is answered on `cmd/result`: a refused one with why, so
    /// the rule or person that sent it isn't left with "unconfirmed".
    #[tokio::test]
    async fn a_command_that_cant_be_carried_out_says_why() {
        let rt = signed_in_at("http://127.0.0.1:9");
        let said = rt
            .apply("mysa.nobody", &serde_json::json!({ "heat_setpoint": 21 }))
            .await;
        assert!(!said.ok);
        assert_eq!(said.code.as_deref(), Some("unknown_device"));

        with_baseboard(&rt);
        let said = rt
            .apply("mysa.bb-1", &serde_json::json!({ "hvac_mode": "cool" }))
            .await;
        assert!(!said.ok);
        assert_eq!(said.code.as_deref(), Some("rejected"));
        assert!(
            said.message.as_deref().unwrap().contains("mode \"cool\""),
            "{said:?}"
        );
    }

    #[tokio::test]
    async fn a_command_mysa_refuses_says_so_and_one_it_takes_is_ok() {
        let fake = crate::fake::serve(vec![(400, r#"{"error":"invalid_request"}"#)]).await;
        let rt = signed_in_at(&fake.base);
        with_baseboard(&rt);
        let said = rt
            .apply("mysa.bb-1", &serde_json::json!({ "heat_setpoint": 22 }))
            .await;
        assert!(!said.ok);
        assert_eq!(said.code.as_deref(), Some("refused"));
        assert_eq!(fake.seen(), vec!["PUT /v1/state/bb-1/setpoints/heat"]);

        let fake = crate::fake::serve(vec![
            (204, ""),
            (200, crate::api::fixtures::BASEBOARD_STATE),
        ])
        .await;
        let rt = signed_in_at(&fake.base);
        with_baseboard(&rt);
        let said = rt
            .apply("mysa.bb-1", &serde_json::json!({ "action": "hold" }))
            .await;
        assert!(said.ok, "{said:?}");
    }

    #[test]
    fn only_listed_devices_are_wanted_when_a_list_is_set() {
        let (api, http) = MysaApi::new(None).unwrap();
        let auth = Arc::new(Auth::new(
            &Default::default(),
            http,
            plugin_sdk_rs::PluginStateWriter::test_instance("plugin.mysa"),
        ));
        let mut rt = Runtime {
            api,
            auth,
            publisher: DevicePublisher::test_instance("plugin.mysa"),
            notices: PluginNotices::test_instance(),
            area: None,
            only_devices: vec![],
            known: Mutex::new(HashMap::new()),
            wait_until: Mutex::new(None),
            writes: WriteBudget::default(),
        };
        assert!(rt.wanted("anything"));
        rt.only_devices = vec!["bb-1".into()];
        assert!(rt.wanted("bb-1"));
        assert!(!rt.wanted("ac-1"));
    }

    /// Commands arrive on the new id (`mysa.30c922dd87a8`) and find their
    /// thermostat; the old id finds nothing.
    #[test]
    fn a_command_finds_its_thermostat_by_the_new_id() {
        let (api, http) = MysaApi::new(None).unwrap();
        let auth = Arc::new(Auth::new(
            &Default::default(),
            http,
            plugin_sdk_rs::PluginStateWriter::test_instance("plugin.mysa"),
        ));
        let rt = Runtime {
            api,
            auth,
            publisher: DevicePublisher::test_instance("plugin.mysa"),
            notices: PluginNotices::test_instance(),
            area: None,
            only_devices: vec![],
            known: Mutex::new(HashMap::new()),
            wait_until: Mutex::new(None),
            writes: WriteBudget::default(),
        };
        rt.known
            .lock()
            .unwrap()
            .insert("30C922DD87A8".into(), Known::default());
        assert_eq!(
            rt.device_id("30C922DD87A8").as_deref(),
            Some("mysa.30c922dd87a8")
        );
        assert_eq!(
            rt.mysa_id_for("mysa.30c922dd87a8").as_deref(),
            Some("30C922DD87A8")
        );
        assert_eq!(rt.mysa_id_for("mysa_30c922dd87a8"), None);
    }

    #[tokio::test]
    async fn writes_across_thermostats_stay_under_mysas_limit() {
        // A short window stands in for the minute.
        let window = Duration::from_millis(300);
        let b = WriteBudget {
            window,
            sent: Mutex::default(),
        };
        let start = tokio::time::Instant::now();
        for _ in 0..WRITES_PER_MINUTE {
            b.take().await;
        }
        assert!(start.elapsed() < window / 3, "the first ones go at once");
        b.take().await;
        assert!(start.elapsed() >= window, "the next waits for the window");
        assert_eq!(WriteBudget::default().window, Duration::from_secs(60));
        const {
            assert!(
                WRITES_PER_MINUTE < 15,
                "Mysa allows 15 per app per customer"
            )
        };
    }
}
