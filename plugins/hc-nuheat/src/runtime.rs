//! The running plugin: poll NuHeat, publish what it says, apply commands.
//!
//! ## Notices, and why they are a set rather than a log
//!
//! Everything that can go wrong here is a *condition* an operator can act on —
//! not signed in, token expired, cloud unreachable, rate limited, no
//! thermostats on the account. Each is raised while it holds and cleared the
//! moment it stops, on every poll, because a notice that is only ever raised
//! leaves someone staring at a problem they already fixed.
//!
//! The classification in [`ApiError`] is what makes them distinguishable: an
//! expired token and an unreachable cloud produce different notices with
//! different remedies, rather than one "something went wrong".
//!
//! ## Why reconcile is guarded
//!
//! Devices here come from a cloud account, so an empty or partial fetch is a
//! *fetch failure*, not an empty account. Unregistering on one would delete
//! healthy thermostats — confidently, which is worse than leaving a zombie.
//! Reconcile therefore runs only after a fetch that actually succeeded, which
//! is the `all_sources_succeeded` shape the template describes.

use plugin_sdk_rs::types::{AlertSeverity, PluginAlert, PluginAlertKind, PluginNotice};
use plugin_sdk_rs::{CommandResult, DevicePublisher, PluginNotices};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tracing::{debug, info, warn};

use crate::api::{ApiError, Mode, NuHeatApi, Thermostat};
use crate::auth::Auth;
use crate::config::NuHeatSection;
use crate::device::{self, CommandContext, Intent, ScaleCheck};
use crate::units;

pub const NOTICE_NOT_LINKED: &str = "not_linked";
pub const NOTICE_AUTH_REJECTED: &str = "auth_rejected";
pub const NOTICE_UNREACHABLE: &str = "api_unreachable";
pub const NOTICE_RATE_LIMITED: &str = "rate_limited";
pub const NOTICE_NO_THERMOSTATS: &str = "no_thermostats";
pub const NOTICE_SCALE: &str = "implausible_reading";
pub const NOTICE_UNREADABLE: &str = "unreadable_thermostat";

/// The thermostat reports a fault of its own: a floor sensor, most often.
pub const ALERT_FAULT: &str = "thermostat_fault";

pub fn alert_kinds() -> Vec<PluginAlertKind> {
    vec![PluginAlertKind {
        topic: ALERT_FAULT.into(),
        label: "Thermostat fault".into(),
        description: Some(
            "The thermostat reports a fault, most often a sensor. It may not heat \
             until it is fixed."
                .into(),
        ),
        severity: AlertSeverity::Error,
        default_on: true,
        notify_by_default: false,
    }]
}

/// How long to let NuHeat's cloud settle before reading back what a write did.
///
/// The API acknowledges a mode change before the thermostat has necessarily
/// reported it, so an immediate re-read can return the old setpoint. Publishing
/// that would show the operator their command being undone. A short wait gets
/// the common case right; the poll loop corrects the rest.
const WRITE_SETTLE: Duration = Duration::from_millis(1500);

pub struct Runtime {
    pub api: NuHeatApi,
    pub auth: Arc<Auth>,
    pub publisher: DevicePublisher,
    pub notices: PluginNotices,
    pub area: Option<String>,
    pub only_serials: Vec<String>,
    pub bare_setpoint_is_permanent: bool,
    pub default_hold_hours: Option<i64>,
    /// What this plugin will ask for, after the operator's floor-covering
    /// limits are applied to the thermostat's own range.
    pub limits: units::SetpointLimits,
    /// serial → last known setpoint in °C, for commands that name no
    /// temperature of their own, plus the device-id mapping in both directions.
    known: Mutex<HashMap<String, Known>>,
    /// Nothing goes to NuHeat before this: it asked to wait.
    wait_until: Mutex<Option<std::time::Instant>>,
}

/// When NuHeat asks to wait without saying how long.
const DEFAULT_WAIT: Duration = Duration::from_secs(60);

/// The longest wait taken from a `Retry-After`.
const MAX_WAIT: Duration = Duration::from_secs(24 * 3600);

#[derive(Debug, Clone, Default)]
struct Known {
    setpoint_c: Option<f64>,
    permanently_held: bool,
    name: String,
    /// The fault last raised as an alert, so it is only said when it changes.
    fault: Option<String>,
    /// The end of a hold this plugin asked for, for "Hold ends" when NuHeat
    /// doesn't say. A hold set anywhere else isn't known, so it shows nothing.
    requested_hold: Option<RequestedHold>,
}

/// A timed hold this plugin set: until when, and at what wire setpoint.
#[derive(Debug, Clone, PartialEq)]
struct RequestedHold {
    until: chrono::DateTime<chrono::Utc>,
    setpoint_wire: i64,
}

/// "Hold ends", when NuHeat's own answer doesn't carry it: the end this plugin
/// asked for, while the thermostat is still holding that same target and the
/// end is still ahead. Anything else means the hold is over or was changed
/// elsewhere, and the memory is dropped.
fn remembered_hold_end(
    requested: &mut Option<RequestedHold>,
    reported: &Thermostat,
    now: chrono::DateTime<chrono::Utc>,
) -> Option<String> {
    let holding = reported.mode.and_then(Mode::from_wire) == Some(Mode::Hold);
    let r = requested.as_ref()?;
    if holding && reported.set_point_temperature == Some(r.setpoint_wire) && r.until > now {
        return Some(r.until.format("%Y-%m-%dT%H:%M:%SZ").to_string());
    }
    *requested = None;
    None
}

impl Runtime {
    pub fn new(
        api: NuHeatApi,
        auth: Arc<Auth>,
        publisher: DevicePublisher,
        notices: PluginNotices,
        cfg: &NuHeatSection,
    ) -> Self {
        Self {
            api,
            auth,
            publisher,
            notices,
            area: cfg.area.clone(),
            only_serials: cfg
                .only_serials
                .iter()
                .map(|s| s.trim().to_lowercase())
                .filter(|s| !s.is_empty())
                .collect(),
            bare_setpoint_is_permanent: cfg.setpoint_holds_permanently,
            default_hold_hours: cfg.default_hold_hours,
            limits: cfg.setpoint_limits(),
            known: Mutex::new(HashMap::new()),
            wait_until: Mutex::new(None),
        }
    }

    /// Whether NuHeat asked this plugin to wait, and for how long still.
    fn waiting(&self) -> Option<Duration> {
        let guard = self.wait_until.lock().expect("wait mutex");
        guard.and_then(|t| t.checked_duration_since(std::time::Instant::now()))
    }

    fn wait_for(&self, d: Option<Duration>) {
        let d = d.unwrap_or(DEFAULT_WAIT).min(MAX_WAIT);
        *self.wait_until.lock().expect("wait mutex") = Some(std::time::Instant::now() + d);
    }

    /// Whether config says to publish this thermostat at all.
    fn wanted(&self, serial: &str) -> bool {
        self.only_serials.is_empty() || self.only_serials.contains(&serial.trim().to_lowercase())
    }

    /// The device id for a thermostat serial: `nuheat.<serial>`. `None` for a
    /// serial that makes no valid id.
    fn device_id(&self, serial: &str) -> Option<String> {
        let local = device::local_id(serial)?;
        self.publisher.device_id(&local).ok()
    }

    fn serial_for(&self, device_id: &str) -> Option<String> {
        let guard = self.known.lock().expect("known mutex");
        guard
            .keys()
            .find(|serial| self.device_id(serial).as_deref() == Some(device_id))
            .cloned()
    }

    /// One call to NuHeat with a fresh token; on a `401` or `403`, renew once
    /// and try again, as NuHeat's docs say. A rejected token is not yet a
    /// sign-in that ended.
    async fn call<T, F, Fut>(&self, f: F) -> Result<T, CallError>
    where
        F: Fn(String) -> Fut,
        Fut: std::future::Future<Output = Result<T, ApiError>>,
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

    /// One poll: fetch every thermostat, publish it, reconcile if the fetch
    /// was trustworthy.
    pub async fn poll(&self) {
        if !self.auth.is_linked() {
            self.not_linked("Not signed in to NuHeat, so no thermostats are published.");
            return;
        }
        let thermostats = match self
            .call(|b| async move { self.api.thermostats(&b).await })
            .await
        {
            Ok(list) => {
                self.notices.clear(NOTICE_NOT_LINKED);
                self.clear_transport_notices();
                list
            }
            Err(CallError::Api(e)) => {
                self.notices.clear(NOTICE_NOT_LINKED);
                self.raise_for(&e);
                // Nothing is published and nothing is reconciled. A failed
                // fetch says nothing about which thermostats exist.
                return;
            }
            Err(CallError::Waiting(left)) => {
                debug!(seconds = left.as_secs(), "Waiting, as NuHeat asked");
                return;
            }
            Err(CallError::Token(e)) => {
                debug!(error = %e, "No usable NuHeat token this cycle");
                if self.auth.is_linked() {
                    // Linked, but NuHeat's identity server couldn't be reached.
                    self.notices.raise(
                        PluginNotice::error(
                            NOTICE_UNREACHABLE,
                            format!("Couldn't renew the NuHeat sign-in: {e}"),
                        )
                        .with_remedy("Check this machine's internet connection."),
                    );
                } else {
                    self.not_linked("NuHeat ended the sign-in, so no thermostats are published.");
                }
                return;
            }
        };

        let crate::api::Listing {
            thermostats,
            unreadable,
        } = thermostats;
        let wanted: Vec<&Thermostat> = thermostats
            .iter()
            .filter(|t| self.wanted(&t.serial_number))
            .collect();
        // Entries NuHeat sent that couldn't be read: said, and those already
        // known marked offline rather than left showing their last readings.
        let unreadable: Vec<&crate::api::Unreadable> = unreadable
            .iter()
            .filter(|u| u.serial.as_deref().is_none_or(|s| self.wanted(s)))
            .collect();
        self.unreadable(&unreadable).await;

        if wanted.is_empty() && unreadable.is_empty() {
            self.notices.raise(
                PluginNotice::warning(
                    NOTICE_NO_THERMOSTATS,
                    if thermostats.is_empty() {
                        "This NuHeat account has no thermostats."
                    } else {
                        "No thermostats match the serial numbers this plugin is configured for."
                    },
                )
                .with_remedy(
                    "Check that the account is the one your thermostats are registered to, \
                     and that \"Only these serial numbers\" is empty or correct.",
                ),
            );
        } else {
            self.notices.clear(NOTICE_NO_THERMOSTATS);
        }

        let mut implausible = None;
        for t in &wanted {
            match self.publish(t, None).await {
                Ok(ScaleCheck::Implausible(wire)) => implausible = Some(wire),
                Ok(ScaleCheck::Ok) => {}
                Err(e) => {
                    warn!(
                        serial = %t.serial_number,
                        error = %e,
                        "Could not register or publish the NuHeat thermostat {} (serial {}) to homeCore: {e}. The next poll tries again",
                        t.name.as_deref().unwrap_or("(unnamed)"),
                        t.serial_number
                    )
                }
            }
        }

        // The unit-scale tripwire. If this ever fires, the wire format is not
        // hundredths of a degree and every temperature this plugin publishes is
        // wrong by a factor of ten — worth an error notice rather than a log
        // line no one reads.
        match implausible {
            Some(wire) => self.notices.raise(
                PluginNotice::error(
                    NOTICE_SCALE,
                    format!(
                        "NuHeat reported a temperature ({wire}) that does not decode to a \
                         believable one. Readings are being withheld rather than published wrong."
                    ),
                )
                .with_remedy(
                    "This means NuHeat changed their temperature units. Please report it \
                     against hc-nuheat.",
                ),
            ),
            None => self.notices.clear(NOTICE_SCALE),
        }

        // Only now — after a fetch that succeeded — is it safe to retire what
        // is missing from it.
        let mut live: HashSet<String> = wanted
            .iter()
            .filter_map(|t| self.device_id(&t.serial_number))
            .collect();
        // One that couldn't be read is still on the account.
        for serial in unreadable.iter().filter_map(|u| u.serial.as_deref()) {
            live.extend(self.device_id(serial));
        }
        if unreadable.iter().any(|u| u.serial.is_none()) {
            // Which thermostat it was isn't known, so none can be said to be
            // gone this time.
            warn!("NuHeat listed a thermostat whose serial number can't be read, so this poll can't tell which thermostats are gone: none is removed from homeCore this time; the next poll checks again");
            return;
        }
        match self.publisher.reconcile_devices(live).await {
            Ok(report) => {
                for id in &report.stale_unregistered {
                    info!(
                        device_id = %id,
                        "Removed {id} from homeCore: the linked NuHeat account no longer lists it, or it is no longer among the chosen serial numbers"
                    );
                }
            }
            Err(e) => warn!(
                error = %e,
                "Could not remove thermostats the NuHeat account no longer lists from homeCore: {e}. They stay until the next poll tries again"
            ),
        }
        // Forget what is gone, so a thermostat that comes back is registered
        // again: `publish` registers only one it doesn't know.
        let seen: HashSet<&str> = wanted
            .iter()
            .map(|t| t.serial_number.as_str())
            .chain(unreadable.iter().filter_map(|u| u.serial.as_deref()))
            .collect();
        self.known
            .lock()
            .expect("known mutex")
            .retain(|serial, _| seen.contains(serial.as_str()));
    }

    /// Thermostats on the list that couldn't be read: a warning each, one
    /// notice naming them, and those already published marked offline.
    async fn unreadable(&self, entries: &[&crate::api::Unreadable]) {
        if entries.is_empty() {
            self.notices.clear(NOTICE_UNREADABLE);
            return;
        }
        let mut names = Vec::new();
        for u in entries {
            warn!(
                serial = ?u.serial,
                reason = %u.reason,
                "NuHeat listed the thermostat with serial {} but its entry can't be read: {}. If already published it is marked offline and a notice names it; the next poll tries again",
                u.serial.as_deref().unwrap_or("(unknown)"),
                u.reason
            );
            let Some(serial) = u.serial.as_deref() else {
                names.push("one without a serial number".to_string());
                continue;
            };
            let known = self
                .known
                .lock()
                .expect("known mutex")
                .get(serial)
                .map(|k| k.name.clone());
            names.push(match known.as_deref() {
                Some(name) if !name.is_empty() => name.to_string(),
                _ => serial.to_string(),
            });
            if known.is_some() {
                if let Some(device_id) = self.device_id(serial) {
                    if let Err(e) = self.publisher.set_available(&device_id, false).await {
                        warn!(
                            device_id,
                            error = %e,
                            "Could not mark {device_id} offline in homeCore after NuHeat's entry for it couldn't be read: {e}. It may show its last readings as current; the next poll tries again"
                        );
                    }
                }
            }
        }
        self.notices.raise(
            PluginNotice::warning(
                NOTICE_UNREADABLE,
                format!(
                    "NuHeat sent something this plugin can't read for {}, so it is shown \
                     offline. The other thermostats are unaffected.",
                    names.join(", ")
                ),
            )
            .with_remedy(
                "Usually passing. If it stays, NuHeat changed what it sends; please report it \
                 against hc-nuheat with the plugin's log.",
            ),
        );
    }

    /// Register (idempotently), publish state and availability for one
    /// thermostat.
    ///
    /// `caused_by` carries the command that provoked this, when there was one,
    /// so the UI and the audit log can say what caused the change instead of
    /// showing an anonymous update.
    /// Returns the unit-scale verdict for this thermostat's readings, so the
    /// caller need not build the payload a second time to ask.
    async fn publish(
        &self,
        t: &Thermostat,
        caused_by: Option<&Value>,
    ) -> anyhow::Result<ScaleCheck> {
        let device_id = self
            .device_id(&t.serial_number)
            .ok_or_else(|| anyhow::anyhow!("serial {:?} makes no device id", t.serial_number))?;
        let name = t
            .name
            .as_deref()
            .filter(|n| !n.trim().is_empty())
            .unwrap_or(&t.serial_number);

        let first_time = {
            let mut guard = self.known.lock().expect("known mutex");
            let entry = guard.entry(t.serial_number.clone());
            matches!(entry, std::collections::hash_map::Entry::Vacant(_))
        };

        if first_time {
            self.publisher
                .register_device_full(
                    &device_id,
                    name,
                    Some("thermostat"),
                    self.area.as_deref(),
                    None,
                )
                .await?;
            // Registration and command subscription are separate calls, and
            // doing only the first is the classic silent failure: the device
            // appears, its state updates, and every command goes nowhere.
            self.publisher.subscribe_commands(&device_id).await?;
            // The schema carries the range clients render controls from, so it
            // has to be the *configured* range: a slider offering 30 °C on a
            // floor limited to 27 invites a command this plugin will silently
            // clamp.
            self.publisher
                .register_device_schema(&device_id, &device::device_schema(self.limits))
                .await?;
            info!(
                device_id = %device_id,
                name = %name,
                serial = %t.serial_number,
                "Registered the NuHeat thermostat {name} (serial {}) as {device_id} in homeCore, with its schema and command subscription",
                t.serial_number
            );
        }

        let (mut state, scale_check) = device::state_payload(t);

        let fault = state["error_state"].as_str().map(str::to_owned);
        let fault_changed = {
            let mut guard = self.known.lock().expect("known mutex");
            let entry = guard.entry(t.serial_number.clone()).or_default();
            entry.setpoint_c = state["setpoint"].as_f64();
            entry.permanently_held = state["schedule_mode"] == "permanent_hold";
            entry.name = name.to_string();
            if state["hold_until"].is_null() {
                if let Some(end) =
                    remembered_hold_end(&mut entry.requested_hold, t, chrono::Utc::now())
                {
                    state["hold_until"] = Value::String(end);
                }
            } else {
                entry.requested_hold = None;
            }
            let changed = first_time || entry.fault != fault;
            entry.fault = fault.clone();
            changed
        };
        if fault_changed {
            // Current state, not events: the whole list each time, empty when clear.
            let alerts: Vec<PluginAlert> = fault
                .iter()
                // The thermostat's own words, after its name: "Master Bath Floor: floor sensor open".
                .map(|f| PluginAlert::new(ALERT_FAULT, f.clone()))
                .collect();
            self.publisher.set_alerts(&device_id, &alerts).await?;
        }

        match caused_by {
            Some(command) => {
                self.publisher
                    .publish_state_for_command(
                        &device_id,
                        &state,
                        command,
                        self.publisher.plugin_id(),
                    )
                    .await?
            }
            None => self.publisher.publish_state(&device_id, &state).await?,
        }

        // A thermostat NuHeat knows about but cannot reach is unavailable, not
        // absent — its rules and history stay put, its controls go grey.
        self.publisher.set_available(&device_id, t.online).await?;
        Ok(scale_check)
    }

    /// Apply one command to one device, and say how it went on `cmd/result`:
    /// refused with why, or done. Returns what it said.
    pub async fn apply(&self, device_id: &str, payload: &Value) -> CommandResult {
        let said = match self.carry_out(device_id, payload).await {
            Ok(read_back) => {
                // Said before the read-back's state, which carries the
                // command's correlation id: each settles this command, and a
                // result after it would settle the next one instead.
                self.say(device_id, CommandResult::ok().for_command(payload))
                    .await;
                if let Some(t) = read_back {
                    if let Err(e) = self.publish(&t, Some(payload)).await {
                        warn!(
                            device_id,
                            error = %e,
                            "NuHeat took the command for {device_id}, but publishing the thermostat's new state to homeCore failed: {e}. The next poll publishes it"
                        );
                    }
                }
                return CommandResult::ok();
            }
            Err(said) => said,
        };
        self.say(device_id, said.clone().for_command(payload)).await;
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

    /// The call a command means, made; then the thermostat read back, when it
    /// answers.
    async fn carry_out(
        &self,
        device_id: &str,
        payload: &Value,
    ) -> Result<Option<Thermostat>, CommandResult> {
        let Some(serial) = self.serial_for(device_id) else {
            warn!(
                device_id,
                "Refused a command for {device_id}: it isn't a thermostat on the linked NuHeat account (any more), so nothing was sent"
            );
            return Err(CommandResult::failed(
                "unknown_device",
                "This thermostat isn't on the linked NuHeat account any more, so nothing was sent.",
            ));
        };

        let known = self
            .known
            .lock()
            .expect("known mutex")
            .get(&serial)
            .cloned()
            .unwrap_or_default();
        let ctx = CommandContext {
            bare_setpoint_is_permanent: self.bare_setpoint_is_permanent,
            default_hold_hours: self.default_hold_hours,
            current_setpoint_c: known.setpoint_c,
            permanently_held: known.permanently_held,
        };

        let intent = match device::interpret(payload, ctx, chrono::Utc::now()) {
            Ok(i) => i,
            Err(rejection) => {
                // Refused, not failed. The state is left exactly as it was, so
                // the UI snaps back to what the thermostat is really doing.
                warn!(
                    device_id,
                    serial = %serial,
                    %rejection,
                    "Refused a command for {device_id} (serial {serial}): {rejection}. Nothing was sent to NuHeat"
                );
                return Err(CommandResult::failed(
                    "rejected",
                    format!("Not sent: {rejection}."),
                ));
            }
        };

        if let Intent::Hold { celsius, .. } | Intent::PermanentHold { celsius } = &intent {
            if self.limits.would_clamp(*celsius) {
                info!(
                    device_id,
                    requested = celsius,
                    min = self.limits.min_c,
                    max = self.limits.max_c,
                    "The setpoint {celsius} °C asked of {device_id} is outside the configured range {} to {} °C; sending the nearest allowed value instead",
                    self.limits.min_c,
                    self.limits.max_c
                );
            }
        }

        let result = self
            .call(|bearer| {
                let (intent, serial) = (&intent, &serial);
                async move {
                    match intent {
                        Intent::Auto => self.api.set_auto(&bearer, serial).await,
                        Intent::Hold {
                            celsius,
                            hold_until,
                        } => {
                            self.api
                                .set_hold(
                                    &bearer,
                                    serial,
                                    units::encode_celsius_within(*celsius, self.limits),
                                    hold_until.as_deref(),
                                )
                                .await
                        }
                        Intent::PermanentHold { celsius } => {
                            self.api
                                .set_permanent_hold(
                                    &bearer,
                                    serial,
                                    units::encode_celsius_within(*celsius, self.limits),
                                )
                                .await
                        }
                    }
                }
            })
            .await;

        if let Err(e) = result {
            warn!(
                device_id,
                serial = %serial,
                intent = ?intent,
                error = %e,
                "NuHeat didn't take {intent:?} for {device_id} (serial {serial}): {e}. The thermostat keeps its old setting; the command is reported failed and not retried"
            );
            let code = match &e {
                CallError::Api(e) => {
                    self.raise_for(e);
                    match e {
                        ApiError::RateLimited { .. } => "rate_limited",
                        ApiError::Transport(_) => "unreachable",
                        ApiError::Unauthorized | ApiError::Api { .. } => "refused",
                    }
                }
                CallError::Waiting(_) => "rate_limited",
                CallError::Token(_) => "not_signed_in",
            };
            // Deliberately no state publish. homeCore shows what the device is
            // actually doing, and it is still doing the old thing.
            return Err(CommandResult::failed(
                code,
                format!("NuHeat didn't take it: {e}."),
            ));
        }
        self.clear_transport_notices();

        // Remember the end of a timed hold, for "Hold ends" if NuHeat's answer
        // leaves it out. Any other command ends what was remembered.
        let requested = match &intent {
            Intent::Hold {
                celsius,
                hold_until: Some(until),
            } => chrono::DateTime::parse_from_rfc3339(until)
                .ok()
                .map(|u| RequestedHold {
                    until: u.with_timezone(&chrono::Utc),
                    setpoint_wire: units::encode_celsius_within(*celsius, self.limits),
                }),
            _ => None,
        };
        if let Some(entry) = self.known.lock().expect("known mutex").get_mut(&serial) {
            entry.requested_hold = requested;
        }

        // Read back what the thermostat now reports, rather than echoing the
        // command. This is the whole state contract in one call.
        tokio::time::sleep(WRITE_SETTLE).await;
        match self
            .call(|bearer| {
                let serial = &serial;
                async move { self.api.thermostat(&bearer, serial).await }
            })
            .await
        {
            Ok(t) => Ok(Some(t)),
            // The write succeeded; only the read-back did not. The next poll
            // publishes the truth, so this is a log line and not a notice.
            Err(e) => {
                warn!(
                    device_id,
                    serial = %serial,
                    error = %e,
                    "NuHeat took the command for {device_id} (serial {serial}), but reading the thermostat back failed: {e}. The next poll publishes its state"
                );
                Ok(None)
            }
        }
    }

    /// Turn an API failure into the notice that names it.
    fn raise_for(&self, e: &ApiError) {
        match e {
            ApiError::Unauthorized => {
                self.notices.raise(
                    PluginNotice::error(
                        NOTICE_AUTH_REJECTED,
                        "NuHeat rejected this plugin's sign-in.",
                    )
                    .with_remedy("Use \"Link NuHeat account\" on this page to sign in again."),
                );
            }
            ApiError::RateLimited { retry_after } => {
                // Nothing goes to NuHeat until then, polls included.
                self.wait_for(*retry_after);
                let detail = retry_after
                    .map(|d| format!(" Retrying in about {} s.", d.as_secs()))
                    .unwrap_or_default();
                self.notices.raise(
                    PluginNotice::warning(
                        NOTICE_RATE_LIMITED,
                        format!("NuHeat is rate limiting this plugin.{detail}"),
                    )
                    .with_remedy("Increase \"Check every\" on this page if it keeps happening."),
                );
            }
            ApiError::Transport(msg) => {
                self.notices.raise(
                    PluginNotice::error(
                        NOTICE_UNREACHABLE,
                        format!("Cannot reach the NuHeat cloud: {msg}"),
                    )
                    .with_remedy("Check this machine's internet connection."),
                );
            }
            ApiError::Api { status, body } => {
                self.notices.raise(PluginNotice::error(
                    NOTICE_UNREACHABLE,
                    format!("The NuHeat API returned {status}: {body}"),
                ));
            }
        }
    }

    /// Everything a successful call disproves.
    fn clear_transport_notices(&self) {
        self.notices.clear(NOTICE_UNREACHABLE);
        self.notices.clear(NOTICE_RATE_LIMITED);
        self.notices.clear(NOTICE_AUTH_REJECTED);
    }

    fn not_linked(&self, message: &str) {
        self.notices.raise(
            PluginNotice::warning(NOTICE_NOT_LINKED, message)
                .with_remedy("Use \"Link NuHeat account\" on this page."),
        );
    }

    /// A snapshot for the `status` action, which the plugin's page reads.
    pub fn status(&self) -> Value {
        let guard = self.known.lock().expect("known mutex");
        let mut thermostats: Vec<Value> = guard
            .iter()
            .map(|(serial, k)| {
                serde_json::json!({
                    "device_id": self.device_id(serial),
                    "name": k.name,
                    "serial": serial,
                    "fault": k.fault,
                })
            })
            .collect();
        thermostats.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
        serde_json::json!({
            "linked": self.auth.is_linked(),
            "account": self.auth.account(),
            "own_client": self.auth.uses_own_client(),
            "linked_at": self.auth.linked_at().map(|t| t.to_rfc3339()),
            "token_expires_in_secs": self.auth.expires_in().map(|d| d.num_seconds()),
            "thermostats": thermostats,
            "setpoint_min_c": self.limits.min_c,
            "setpoint_max_c": self.limits.max_c,
        })
    }
}

/// Why a call to NuHeat didn't happen or didn't work.
#[derive(Debug, thiserror::Error)]
pub enum CallError {
    #[error("waiting {0:?} as NuHeat asked")]
    Waiting(Duration),
    #[error("no usable token: {0}")]
    Token(anyhow::Error),
    #[error(transparent)]
    Api(ApiError),
}

/// Modes are published as names; this keeps the mapping honest at compile time
/// by using the same enum the API module parses with.
#[allow(dead_code)]
fn _mode_names_are_shared(m: Mode) -> &'static str {
    m.as_str()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::NuHeatSection;

    fn runtime(cfg: NuHeatSection) -> Runtime {
        let (api, http) = NuHeatApi::new(None).expect("client builds");
        let auth = Arc::new(Auth::new(
            &crate::auth::AuthSettings::default(),
            http,
            plugin_sdk_rs::PluginStateWriter::test_instance("plugin.nuheat"),
        ));
        Runtime::new(
            api,
            auth,
            DevicePublisher::test_instance("plugin.nuheat"),
            PluginNotices::test_instance(),
            &cfg,
        )
    }

    /// A runtime signed in, talking to `base` for both sign-in and the API.
    fn signed_in_at(base: &str) -> Runtime {
        let (api, http) = NuHeatApi::new(Some(base)).expect("client builds");
        let auth = Arc::new(Auth::new(
            &crate::auth::AuthSettings {
                identity_base: Some(base.into()),
                ..Default::default()
            },
            http,
            plugin_sdk_rs::PluginStateWriter::test_instance("plugin.nuheat"),
        ));
        auth.set_tokens(crate::auth::Tokens {
            access_token: Some("a".into()),
            expires_at: Some(chrono::Utc::now() + chrono::Duration::hours(1)),
            refresh_token: Some("r".into()),
            ..Default::default()
        });
        Runtime::new(
            api,
            auth,
            DevicePublisher::test_instance("plugin.nuheat"),
            PluginNotices::test_instance(),
            &NuHeatSection::default(),
        )
    }

    /// A thermostat taken off the account is forgotten, so it is registered
    /// again if it comes back, and the page stops listing it.
    #[tokio::test]
    async fn a_thermostat_gone_from_the_account_is_forgotten() {
        let fake = crate::fake::serve(vec![(200, "[]")]).await;
        let rt = signed_in_at(&fake.base);
        rt.known
            .lock()
            .unwrap()
            .insert("1499664".into(), Known::default());
        rt.poll().await;
        assert_eq!(fake.seen(), vec!["GET /api/v2/Thermostat"]);
        assert!(rt.known.lock().unwrap().is_empty());
        assert_eq!(rt.status()["thermostats"], serde_json::json!([]));
    }

    fn raised(rt: &Runtime) -> Vec<String> {
        rt.notices.current().into_iter().map(|n| n.code).collect()
    }

    /// One thermostat NuHeat sends in a shape this plugin can't read failed
    /// the whole list: every thermostat went without readings, silently
    /// past a generic "API returned 200" notice. Now the others publish, the
    /// odd one is named, and it isn't retired as gone.
    #[tokio::test]
    async fn one_odd_thermostat_does_not_fail_the_poll() {
        let fake = crate::fake::serve(vec![(
            200,
            r#"[{"serialNumber":"111","name":"Bath","currentTemperature":2224,"online":true},
                {"serialNumber":"222","name":"Kitchen","currentTemperature":"warm"}]"#,
        )])
        .await;
        let rt = signed_in_at(&fake.base);
        rt.known.lock().unwrap().insert(
            "222".into(),
            Known {
                name: "Kitchen".into(),
                ..Known::default()
            },
        );
        rt.poll().await;
        assert!(
            rt.known.lock().unwrap().contains_key("222"),
            "the odd one isn't forgotten"
        );
        assert!(!raised(&rt).contains(&NOTICE_NO_THERMOSTATS.to_string()));
        let notices = rt.notices.current();
        let n = notices
            .iter()
            .find(|n| n.code == NOTICE_UNREADABLE)
            .expect("named");
        assert!(n.message.contains("Kitchen"), "{}", n.message);
        assert!(!raised(&rt).contains(&NOTICE_UNREACHABLE.to_string()));
    }

    #[test]
    fn a_listing_sets_aside_what_it_cannot_read() {
        let l = crate::api::Listing::from_entries(vec![
            serde_json::json!({"serialNumber": "1"}),
            serde_json::json!({"serialNumber": "2", "online": "yes"}),
            serde_json::json!({"name": "no serial"}),
            serde_json::json!(42),
        ]);
        assert_eq!(l.thermostats.len(), 1);
        let serials: Vec<_> = l.unreadable.iter().map(|u| u.serial.clone()).collect();
        assert_eq!(serials, vec![Some("2".to_string()), None, None]);
    }

    /// NuHeat turned the token down before its time (revoked, or the clock
    /// is off): renew it and ask again, as NuHeat's docs say, rather than
    /// telling the person to sign in again and waiting out the hour.
    #[tokio::test]
    async fn a_rejected_token_is_renewed_and_the_call_made_again() {
        let fake = crate::fake::serve(vec![
            (401, ""),
            (
                200,
                r#"{"access_token":"b","expires_in":3600,"refresh_token":"r2"}"#,
            ),
            (200, "[]"),
        ])
        .await;
        let rt = signed_in_at(&fake.base);
        rt.poll().await;
        assert_eq!(
            fake.seen(),
            vec![
                "GET /api/v2/Thermostat",
                "POST /connect/token",
                "GET /api/v2/Thermostat"
            ]
        );
        assert!(!raised(&rt).contains(&NOTICE_AUTH_REJECTED.to_string()));
    }

    /// Told to wait, it waits: no call to NuHeat, polls and commands
    /// included, until `Retry-After` has passed.
    #[tokio::test]
    async fn a_rate_limit_stops_calls_until_retry_after() {
        let fake = crate::fake::serve(vec![(200, "[]")]).await;
        let rt = signed_in_at(&fake.base);
        rt.raise_for(&ApiError::RateLimited {
            retry_after: Some(Duration::from_secs(30)),
        });
        rt.poll().await;
        assert!(fake.seen().is_empty(), "{:?}", fake.seen());
        assert!(raised(&rt).contains(&NOTICE_RATE_LIMITED.to_string()));
        rt.known
            .lock()
            .unwrap()
            .insert("1499664".into(), Known::default());
        let said = rt
            .apply("nuheat.1499664", &serde_json::json!({ "setpoint": 21 }))
            .await;
        assert_eq!(said.code.as_deref(), Some("rate_limited"));
        assert!(fake.seen().is_empty());
        // A Retry-After no clock can add doesn't panic.
        rt.raise_for(&ApiError::RateLimited {
            retry_after: Some(Duration::from_secs(u64::MAX)),
        });
    }

    /// Every command is answered on `cmd/result`, a refused one with why.
    #[tokio::test]
    async fn a_command_that_cant_be_carried_out_says_why() {
        let fake = crate::fake::serve(vec![(400, "bad hold")]).await;
        let rt = signed_in_at(&fake.base);
        let said = rt
            .apply("nuheat.nobody", &serde_json::json!({ "setpoint": 21 }))
            .await;
        assert!(!said.ok);
        assert_eq!(said.code.as_deref(), Some("unknown_device"));

        rt.known
            .lock()
            .unwrap()
            .insert("1499664".into(), Known::default());
        let said = rt
            .apply(
                "nuheat.1499664",
                &serde_json::json!({ "schedule_mode": "sideways" }),
            )
            .await;
        assert!(!said.ok);
        assert_eq!(said.code.as_deref(), Some("rejected"));
        assert!(said.message.as_deref().unwrap().contains("sideways"));

        let said = rt
            .apply("nuheat.1499664", &serde_json::json!({ "setpoint": 21 }))
            .await;
        assert!(!said.ok);
        assert_eq!(said.code.as_deref(), Some("refused"));
        assert_eq!(fake.seen(), vec!["PUT /api/v2/Mode/Hold"]);
    }

    #[tokio::test]
    async fn a_command_nuheat_takes_is_ok() {
        let fake = crate::fake::serve(vec![
            (200, ""),
            (
                200,
                r#"{"serialNumber":"1499664","currentTemperature":2100,"setPointTemperature":2100,"online":true,"mode":1}"#,
            ),
        ])
        .await;
        let rt = signed_in_at(&fake.base);
        rt.known
            .lock()
            .unwrap()
            .insert("1499664".into(), Known::default());
        let said = rt
            .apply(
                "nuheat.1499664",
                &serde_json::json!({ "action": "resume_schedule" }),
            )
            .await;
        assert!(said.ok, "{said:?}");
        assert_eq!(
            fake.seen(),
            vec!["PUT /api/v2/Mode/Auto", "GET /api/v2/Thermostat/1499664"]
        );
    }

    #[test]
    fn an_empty_serial_filter_publishes_everything() {
        let rt = runtime(NuHeatSection::default());
        assert!(rt.wanted("12345678"));
        assert!(rt.wanted("anything"));
    }

    /// Commands arrive on the new id (`nuheat.1499664`) and find their serial;
    /// the old id finds nothing.
    #[test]
    fn a_command_finds_its_thermostat_by_the_new_id() {
        let rt = runtime(NuHeatSection::default());
        rt.known
            .lock()
            .unwrap()
            .insert("1499664".into(), Known::default());
        assert_eq!(rt.device_id("1499664").as_deref(), Some("nuheat.1499664"));
        assert_eq!(rt.serial_for("nuheat.1499664").as_deref(), Some("1499664"));
        assert_eq!(rt.serial_for("nuheat_1499664"), None);
    }

    #[test]
    fn a_serial_filter_is_case_and_whitespace_insensitive() {
        let rt = runtime(NuHeatSection {
            only_serials: vec![" ABC123 ".into()],
            ..NuHeatSection::default()
        });
        assert!(rt.wanted("abc123"));
        assert!(rt.wanted("ABC123"));
        assert!(!rt.wanted("other"));
    }

    /// An empty string in the list is an operator deleting a row badly. Taken
    /// literally it would filter every thermostat out and leave them wondering
    /// where their devices went.
    #[test]
    fn blank_entries_in_the_serial_filter_are_ignored() {
        let rt = runtime(NuHeatSection {
            only_serials: vec!["".into(), "  ".into()],
            ..NuHeatSection::default()
        });
        assert!(rt.wanted("anything"));
    }

    #[test]
    fn a_status_snapshot_reports_what_the_plugin_knows() {
        let rt = runtime(NuHeatSection::default());
        let status = rt.status();
        assert_eq!(status["linked"], serde_json::json!(false));
        assert_eq!(status["own_client"], serde_json::json!(false));
        assert_eq!(status["linked_at"], Value::Null);
        assert_eq!(status["thermostats"], serde_json::json!([]));
    }

    #[test]
    fn a_fault_is_an_error_alert_on_by_default() {
        let kinds = alert_kinds();
        assert_eq!(kinds.len(), 1);
        assert_eq!(kinds[0].topic, ALERT_FAULT);
        assert!(kinds[0].default_on);
        assert!(matches!(kinds[0].severity, AlertSeverity::Error));
    }

    /// "Hold ends" from the end this plugin asked for, only while that same
    /// hold is what the thermostat reports, and never for a hold set elsewhere.
    #[test]
    fn a_hold_s_end_is_the_one_asked_for_while_that_hold_lasts() {
        let now = chrono::Utc::now();
        let until = now + chrono::Duration::hours(1);
        let asked = || {
            Some(RequestedHold {
                until,
                setpoint_wire: 2111,
            })
        };
        let reported = |mode: i64, setpoint: i64| Thermostat {
            mode: Some(mode),
            set_point_temperature: Some(setpoint),
            ..Thermostat::default()
        };

        let mut memory = asked();
        let shown = remembered_hold_end(&mut memory, &reported(2, 2111), now);
        assert_eq!(shown, Some(until.format("%Y-%m-%dT%H:%M:%SZ").to_string()));
        assert!(memory.is_some());

        // Changed in NuHeat's app to another target: not ours any more.
        let mut memory = asked();
        assert_eq!(
            remembered_hold_end(&mut memory, &reported(2, 2200), now),
            None
        );
        assert!(memory.is_none());

        // Back on its schedule, or past the end: over.
        let mut memory = asked();
        assert_eq!(
            remembered_hold_end(&mut memory, &reported(1, 2111), now),
            None
        );
        assert!(memory.is_none());
        let mut memory = asked();
        let later = until + chrono::Duration::minutes(1);
        assert_eq!(
            remembered_hold_end(&mut memory, &reported(2, 2111), later),
            None
        );

        // A hold set elsewhere: nothing remembered, nothing shown.
        let mut memory = None;
        assert_eq!(
            remembered_hold_end(&mut memory, &reported(2, 2111), now),
            None
        );
    }
}
