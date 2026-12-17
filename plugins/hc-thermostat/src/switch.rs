//! Switching another plugin's plug or switch, through homeCore's REST API.
//!
//! A thermostat's switch belongs to another plugin, and a plugin may not
//! publish to another plugin's command topic on either broker. So every on and
//! off goes to `PATCH {api}/devices/{actuator}/state` with the key homeCore
//! grants this plugin (`api_scopes = ["devices:command"]`), and homeCore
//! checks, records and confirms it like any other command — adding its own
//! change metadata (`_hc`), so the body is the payload alone.
//!
//! The requests run on a task of their own, one at a time and in order (an ON
//! then an OFF must not arrive the other way round), so a slow or unreachable
//! homeCore never holds up the control loop. A request that fails is logged
//! and left to the controller: an unconfirmed switch is asked again, less
//! often each time, and raises `actuator_not_responding` after 30 s.
//!
//! Until homeCore has sent a key that may command devices (or after it
//! refused the one it sent), nothing is sent — there is no MQTT fallback.
//! The last command for each switch is kept, the `api_access_missing` notice
//! says why nothing switches, and the kept commands go out the moment access
//! arrives.

use plugin_sdk_rs::types::PluginNotice;
use plugin_sdk_rs::ApiAccess;
use serde_json::Value;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{mpsc, oneshot, watch};
use tracing::{debug, error, info, warn};

/// The scope commanding a device takes (`DevicesCommand` in core accepts it,
/// or `devices:write`, which also lets a key rename and delete devices).
pub const SCOPE: &str = "devices:command";
/// The notice raised while the plugin can't switch anything.
pub const NOTICE_CODE: &str = "api_access_missing";
/// One request's longest wait.
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
/// How long after start a missing key counts as missing: homeCore sends it
/// shortly after the plugin publishes its manifest.
pub const ACCESS_GRACE: Duration = Duration::from_secs(20);

/// The request for one switch command: where, and what. The key goes in the
/// `Authorization` header, `Bearer {key}`.
pub fn command_url(base: &str, actuator: &str) -> Result<reqwest::Url, String> {
    let mut url = reqwest::Url::parse(&format!("{}/devices", base.trim_end_matches('/')))
        .map_err(|e| format!("homeCore's API address {base:?} isn't a URL: {e}"))?;
    url.path_segments_mut()
        .map_err(|_| format!("homeCore's API address {base:?} can't take a path"))?
        .push(actuator)
        .push("state");
    Ok(url)
}

/// Whether `access` may command a device. A key that lists no scopes is
/// tried: homeCore says what is missing if anything is.
pub fn may_command(access: &ApiAccess) -> bool {
    access.scopes.is_empty()
        || access
            .scopes
            .iter()
            .any(|s| s == SCOPE || s == "devices:write")
}

/// How one request went.
#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    Sent,
    /// homeCore turned the key down (401/403): kept until new access arrives.
    Refused(String),
    /// Anything else: the controller's retries take it from here.
    Failed(String),
}

/// Send one command.
pub async fn send(
    http: &reqwest::Client,
    access: &ApiAccess,
    actuator: &str,
    payload: &Value,
) -> Outcome {
    let url = match command_url(&access.url, actuator) {
        Ok(u) => u,
        Err(e) => return Outcome::Failed(e),
    };
    let res = http
        .patch(url)
        .bearer_auth(&access.key)
        .json(payload)
        .send()
        .await;
    let res = match res {
        Ok(r) => r,
        Err(e) if e.is_timeout() => {
            return Outcome::Failed("homeCore didn't answer in time".to_string())
        }
        Err(e) => return Outcome::Failed(format!("couldn't reach homeCore: {e}")),
    };
    let status = res.status();
    if status.is_success() {
        return Outcome::Sent;
    }
    // Only for the words of the failure, which is reported either way.
    let body = res.text().await.unwrap_or_default();
    let said = serde_json::from_str::<Value>(&body)
        .ok()
        .and_then(|v| v.get("error").and_then(Value::as_str).map(str::to_string))
        .unwrap_or_else(|| body.chars().take(200).collect());
    let what = format!("homeCore answered {}: {said}", status.as_u16());
    match status.as_u16() {
        401 | 403 => Outcome::Refused(what),
        _ => Outcome::Failed(what),
    }
}

/// The HTTP client for homeCore's API, with [`REQUEST_TIMEOUT`]. It falls
/// back (said at error) to a plain one, which only fails the same way.
pub fn http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(REQUEST_TIMEOUT)
        .build()
        .unwrap_or_else(|e| {
            error!(error = %e, "Could not build the HTTP client for homeCore's API with a {} s timeout: {e}. Using a plain client without the timeout instead", REQUEST_TIMEOUT.as_secs());
            reqwest::Client::new()
        })
}

enum Job {
    Send {
        actuator: String,
        payload: Value,
    },
    /// Answered with how many commands are kept unsent for want of access.
    Drain(oneshot::Sender<usize>),
}

/// How waiting for the queue went.
#[derive(Debug, PartialEq, Eq)]
pub enum Drained {
    /// Everything was tried.
    Done,
    /// Everything was tried; these many are kept for want of access.
    Kept(usize),
    /// Still sending at the timeout.
    TimedOut,
    /// The sending task has stopped.
    Gone,
}

/// The handle the bridge holds: queue a command, wait for the queue to empty
/// (stopping), and read the access notice to keep in the plugin's set.
#[derive(Clone)]
pub struct Switcher {
    tx: mpsc::UnboundedSender<Job>,
    notice: Arc<Mutex<Option<PluginNotice>>>,
}

impl Switcher {
    /// Start the sending task. `access` is the SDK's
    /// [`api_access_updates`](plugin_sdk_rs::ManagementHandle::api_access_updates).
    pub fn spawn(
        access: watch::Receiver<Option<ApiAccess>>,
        notices: plugin_sdk_rs::PluginNotices,
    ) -> Self {
        Self::spawn_with(access, notices, ACCESS_GRACE)
    }

    pub fn spawn_with(
        access: watch::Receiver<Option<ApiAccess>>,
        notices: plugin_sdk_rs::PluginNotices,
        grace: Duration,
    ) -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        let notice = Arc::new(Mutex::new(None));
        let http = http_client();
        let task = Task {
            http,
            access,
            notices,
            notice: Arc::clone(&notice),
            kept: Vec::new(),
            refused: None,
            grace_until: tokio::time::Instant::now() + grace,
        };
        tokio::spawn(task.run(rx));
        Self { tx, notice }
    }

    /// Queue a command to a switch.
    pub fn command(&self, actuator: &str, payload: Value) {
        let job = Job::Send {
            actuator: actuator.to_string(),
            payload,
        };
        if self.tx.send(job).is_err() {
            // The sending task is gone (it only ends when this handle does,
            // or by a panic): nothing can switch. The controller keeps the
            // command unconfirmed and its alert up.
            error!(actuator, "Could not send the command to switch {actuator}: the task that sends switch commands has stopped (it crashed). The thermostat keeps it unconfirmed with its alert up; restart the plugin");
        }
    }

    /// Wait until everything queued so far has been tried, or `timeout`.
    /// Says (at error) what may not have reached homeCore: stopping is the
    /// last chance to send a heater's OFF.
    pub async fn drain(&self, timeout: Duration) -> Drained {
        let (tx, rx) = oneshot::channel();
        if self.tx.send(Job::Drain(tx)).is_err() {
            error!("Stopping, but the task that sends switch commands has already stopped (it crashed): commands queued for the switches, a heater's OFF among them, may not have been sent. Check the heaters");
            return Drained::Gone;
        }
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(0)) => Drained::Done,
            Ok(Ok(kept)) => {
                error!(
                    commands = kept,
                    "Stopping with {kept} switch commands never sent, as homeCore has not granted this plugin API access: they are dropped. Check the heaters",
                );
                Drained::Kept(kept)
            }
            Ok(Err(_)) => {
                error!("Stopping, but the task that sends switch commands crashed while sending: commands to the switches, a heater's OFF among them, may not have been sent. Check the heaters");
                Drained::Gone
            }
            Err(_) => {
                error!(
                    waited_ms = timeout.as_millis() as u64,
                    "Stopping, but switch commands were still being sent after {} ms: they may not arrive, so check the heaters",
                    timeout.as_millis()
                );
                Drained::TimedOut
            }
        }
    }

    /// The `api_access_missing` notice, while it stands.
    pub fn notice(&self) -> Option<PluginNotice> {
        self.notice.lock().ok().and_then(|n| n.clone())
    }
}

struct Task {
    http: reqwest::Client,
    access: watch::Receiver<Option<ApiAccess>>,
    notices: plugin_sdk_rs::PluginNotices,
    notice: Arc<Mutex<Option<PluginNotice>>>,
    /// The last command for each switch that couldn't be sent for want of
    /// access, oldest first.
    kept: Vec<(String, Value)>,
    /// What homeCore said when it turned the current key down.
    refused: Option<String>,
    grace_until: tokio::time::Instant,
}

impl Task {
    async fn run(mut self, mut rx: mpsc::UnboundedReceiver<Job>) {
        let mut access_open = true;
        loop {
            let notice_due = self.notice_is_none() && !self.kept.is_empty();
            let grace = self.grace_until;
            tokio::select! {
                job = rx.recv() => match job {
                    Some(Job::Send { actuator, payload }) => self.command(actuator, payload).await,
                    // Whoever asked may have stopped waiting: nothing to tell.
                    Some(Job::Drain(done)) => { let _ = done.send(self.kept.len()); }
                    None => break,
                },
                changed = self.access.changed(), if access_open => {
                    if changed.is_err() {
                        access_open = false;
                        continue;
                    }
                    self.refused = None;
                    self.resend_kept().await;
                }
                _ = tokio::time::sleep_until(grace), if notice_due => {
                    self.say();
                }
            }
        }
    }

    fn notice_is_none(&self) -> bool {
        self.notice.lock().map(|n| n.is_none()).unwrap_or(true)
    }

    /// Usable access: present, able to command, and not turned down.
    fn usable(&self) -> Option<ApiAccess> {
        if self.refused.is_some() {
            return None;
        }
        self.access.borrow().clone().filter(may_command)
    }

    async fn command(&mut self, actuator: String, payload: Value) {
        self.kept.retain(|(a, _)| *a != actuator);
        match self.usable() {
            Some(access) => self.try_send(&access, actuator, payload).await,
            None => {
                debug!(actuator = %actuator, "No REST access yet; keeping the command");
                self.kept.push((actuator, payload));
                if tokio::time::Instant::now() >= self.grace_until {
                    self.say();
                }
            }
        }
    }

    async fn try_send(&mut self, access: &ApiAccess, actuator: String, payload: Value) {
        debug!(actuator = %actuator, on = ?payload.get("on"), "Sending {payload} to switch {actuator} through homeCore's API");
        match send(&self.http, access, &actuator, &payload).await {
            Outcome::Sent => self.unsay(),
            Outcome::Refused(e) => {
                warn!(actuator = %actuator, error = %e, "homeCore refused this plugin's API key when switching {actuator}: {e}. No switch is commanded until homeCore sends a new key; the command is kept and sent then");
                self.refused = Some(e);
                self.kept.push((actuator, payload));
                self.say();
            }
            Outcome::Failed(e) => {
                warn!(actuator = %actuator, error = %e, "Could not send the command to switch {actuator} through homeCore's API: {e}. The thermostat asks again if the switch does not confirm");
            }
        }
    }

    async fn resend_kept(&mut self) {
        let Some(access) = self.usable() else {
            if !self.kept.is_empty() {
                self.say();
            }
            return;
        };
        if self.kept.is_empty() {
            self.unsay();
            return;
        }
        info!(
            commands = self.kept.len(),
            "homeCore granted this plugin API access; sending the {} switch commands kept until now",
            self.kept.len()
        );
        for (actuator, payload) in std::mem::take(&mut self.kept) {
            if self.refused.is_some() {
                self.kept.push((actuator, payload));
            } else {
                self.try_send(&access, actuator, payload).await;
            }
        }
    }

    /// Raise the notice, worded for why.
    fn say(&mut self) {
        let granted = self.access.borrow().clone();
        let message = match (&self.refused, &granted) {
            (Some(e), _) => format!(
                "Can't switch any plug or switch: homeCore turned down this plugin's API key \
                 ({e}). Thermostats switch through homeCore's API and will switch again once \
                 homeCore grants access."
            ),
            (None, Some(a)) if !may_command(a) => format!(
                "Can't switch any plug or switch: homeCore granted this plugin API access \
                 without `{SCOPE}`. Thermostats switch through homeCore's API and will switch \
                 once homeCore grants it."
            ),
            _ => "Can't switch any plug or switch until homeCore grants this plugin API \
                  access. Thermostats switch through homeCore's API; the commands are kept \
                  and sent once access arrives."
                .to_string(),
        };
        let n = PluginNotice::warning(NOTICE_CODE, message).with_remedy(format!(
            "Restart the plugin so homeCore sends it a key, and check homeCore's log for why \
             a key with `{SCOPE}` wasn't granted."
        ));
        if let Ok(mut slot) = self.notice.lock() {
            *slot = Some(n.clone());
        }
        self.notices.raise(n);
    }

    fn unsay(&mut self) {
        let had = self
            .notice
            .lock()
            .map(|mut n| n.take().is_some())
            .unwrap_or(false);
        if had {
            info!("A switch command went through homeCore's API again; the notice about missing API access is cleared");
            self.notices.clear(NOTICE_CODE);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    /// One request as the mock server saw it.
    #[derive(Debug, Clone)]
    struct Seen {
        method: String,
        path: String,
        auth: Option<String>,
        body: Value,
    }

    /// An HTTP server on 127.0.0.1 that records each request and answers
    /// with `status` and `body` (after `delay`).
    async fn mock(
        status: u16,
        body: &'static str,
        delay: Duration,
    ) -> (String, Arc<Mutex<Vec<Seen>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&seen);
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    return;
                };
                let log = Arc::clone(&log);
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 4096];
                    let (head, rest) = loop {
                        let n = sock.read(&mut chunk).await.unwrap_or(0);
                        if n == 0 {
                            return;
                        }
                        buf.extend_from_slice(&chunk[..n]);
                        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            break (
                                String::from_utf8_lossy(&buf[..i]).to_string(),
                                buf[i + 4..].to_vec(),
                            );
                        }
                    };
                    let mut lines = head.lines();
                    let first: Vec<&str> = lines.next().unwrap_or("").split(' ').collect();
                    let mut len = 0usize;
                    let mut auth = None;
                    for l in lines {
                        let (k, v) = l.split_once(':').unwrap_or((l, ""));
                        match k.to_ascii_lowercase().as_str() {
                            "content-length" => len = v.trim().parse().unwrap_or(0),
                            "authorization" => auth = Some(v.trim().to_string()),
                            _ => {}
                        }
                    }
                    let mut got = rest;
                    while got.len() < len {
                        let n = sock.read(&mut chunk).await.unwrap_or(0);
                        if n == 0 {
                            break;
                        }
                        got.extend_from_slice(&chunk[..n]);
                    }
                    log.lock().unwrap().push(Seen {
                        method: first.first().unwrap_or(&"").to_string(),
                        path: first.get(1).unwrap_or(&"").to_string(),
                        auth,
                        body: serde_json::from_slice(&got).unwrap_or(Value::Null),
                    });
                    tokio::time::sleep(delay).await;
                    let reply = format!(
                        "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\n\
                         content-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(reply.as_bytes()).await;
                });
            }
        });
        (format!("http://{addr}/api/v1"), seen)
    }

    fn access(url: &str, scopes: &[&str]) -> ApiAccess {
        ApiAccess {
            url: url.to_string(),
            key: "hc_sk_test".into(),
            scopes: scopes.iter().map(|s| s.to_string()).collect(),
        }
    }

    async fn until(what: impl Fn() -> bool) {
        for _ in 0..200 {
            if what() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("timed out");
    }

    #[test]
    fn the_url_names_the_switch() {
        assert_eq!(
            command_url("http://127.0.0.1:8080/api/v1", "zwave.39")
                .unwrap()
                .as_str(),
            "http://127.0.0.1:8080/api/v1/devices/zwave.39/state"
        );
        assert_eq!(
            command_url("http://h/api/v1/", "odd id/x")
                .unwrap()
                .as_str(),
            "http://h/api/v1/devices/odd%20id%2Fx/state"
        );
        assert!(command_url("not a url", "a").is_err());
    }

    #[test]
    fn only_a_key_that_may_command_is_used() {
        assert!(may_command(&access("http://h", &["devices:command"])));
        assert!(may_command(&access("http://h", &["devices:write"])));
        assert!(may_command(&access("http://h", &[])));
        assert!(!may_command(&access("http://h", &["devices:read"])));
    }

    #[tokio::test]
    async fn a_command_is_a_patch_with_the_key_and_the_payload() {
        let (url, seen) = mock(202, r#"{"status":"accepted"}"#, Duration::ZERO).await;
        let http = reqwest::Client::new();
        let out = send(
            &http,
            &access(&url, &["devices:command"]),
            "zwave.39",
            &json!({"on": true}),
        )
        .await;
        assert_eq!(out, Outcome::Sent);
        let s = seen.lock().unwrap()[0].clone();
        assert_eq!(s.method, "PATCH");
        assert_eq!(s.path, "/api/v1/devices/zwave.39/state");
        assert_eq!(s.auth.as_deref(), Some("Bearer hc_sk_test"));
        // Core adds its own `_hc`: the plugin sends the payload alone.
        assert_eq!(s.body, json!({"on": true}));
    }

    #[tokio::test]
    async fn errors_are_told_apart() {
        let http = reqwest::Client::new();
        let p = json!({"on": false});
        let (url, _) = mock(
            403,
            r#"{"error":"scope 'devices:command' required"}"#,
            Duration::ZERO,
        )
        .await;
        assert_eq!(
            send(&http, &access(&url, &[]), "a.b", &p).await,
            Outcome::Refused("homeCore answered 403: scope 'devices:command' required".into())
        );
        let (url, _) = mock(401, "", Duration::ZERO).await;
        assert!(matches!(
            send(&http, &access(&url, &[]), "a.b", &p).await,
            Outcome::Refused(_)
        ));
        let (url, _) = mock(404, r#"{"error":"no device a.b"}"#, Duration::ZERO).await;
        assert_eq!(
            send(&http, &access(&url, &[]), "a.b", &p).await,
            Outcome::Failed("homeCore answered 404: no device a.b".into())
        );
        let (url, _) = mock(500, "boom", Duration::ZERO).await;
        assert!(matches!(
            send(&http, &access(&url, &[]), "a.b", &p).await,
            Outcome::Failed(_)
        ));
        // Nothing listening.
        let gone = {
            let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
            format!("http://{}/api/v1", l.local_addr().unwrap())
        };
        assert!(matches!(
            send(&http, &access(&gone, &[]), "a.b", &p).await,
            Outcome::Failed(_)
        ));
    }

    #[tokio::test]
    async fn a_hung_request_times_out() {
        let (url, _) = mock(202, "{}", Duration::from_secs(2)).await;
        let http = reqwest::Client::builder()
            .timeout(Duration::from_millis(200))
            .build()
            .unwrap();
        let out = send(&http, &access(&url, &[]), "a.b", &json!({"on": false})).await;
        assert!(
            matches!(&out, Outcome::Failed(e) if e.contains("didn't answer")),
            "{out:?}"
        );
    }

    #[tokio::test]
    async fn without_access_commands_are_kept_said_and_sent_when_it_arrives() {
        let (url, seen) = mock(202, "{}", Duration::ZERO).await;
        let (atx, arx) = watch::channel(None);
        let notices = plugin_sdk_rs::PluginNotices::test_instance();
        let sw = Switcher::spawn_with(arx, notices.clone(), Duration::ZERO);
        sw.command("zwave.39", json!({"on": true}));
        sw.command("zwave.40", json!({"on": true}));
        // The later command to the same switch replaces the earlier one.
        sw.command("zwave.39", json!({"on": false}));
        assert_eq!(
            sw.drain(Duration::from_secs(2)).await,
            Drained::Kept(2),
            "stopping now would say two are unsent"
        );
        assert!(
            seen.lock().unwrap().is_empty(),
            "nothing goes without a key"
        );
        let n = sw.notice().expect("the notice is raised");
        assert_eq!(n.code, NOTICE_CODE);
        assert!(notices.current().iter().any(|n| n.code == NOTICE_CODE));

        atx.send_replace(Some(access(&url, &["devices:command"])));
        until(|| seen.lock().unwrap().len() == 2).await;
        let got: Vec<(String, Value)> = seen
            .lock()
            .unwrap()
            .iter()
            .map(|s| (s.path.clone(), s.body.clone()))
            .collect();
        assert_eq!(
            got,
            vec![
                ("/api/v1/devices/zwave.40/state".into(), json!({"on": true})),
                (
                    "/api/v1/devices/zwave.39/state".into(),
                    json!({"on": false})
                ),
            ]
        );
        assert!(sw.notice().is_none());
        assert!(!notices.current().iter().any(|n| n.code == NOTICE_CODE));
    }

    #[tokio::test]
    async fn the_notice_waits_out_the_start() {
        let (_atx, arx) = watch::channel(None);
        let notices = plugin_sdk_rs::PluginNotices::test_instance();
        let sw = Switcher::spawn_with(arx, notices, Duration::from_millis(200));
        sw.command("a.b", json!({"on": true}));
        sw.drain(Duration::from_secs(1)).await;
        assert!(
            sw.notice().is_none(),
            "not said while the key may be coming"
        );
        until(|| sw.notice().is_some()).await;
    }

    #[tokio::test]
    async fn a_key_without_the_scope_sends_nothing() {
        let (url, seen) = mock(202, "{}", Duration::ZERO).await;
        let (_atx, arx) = watch::channel(Some(access(&url, &["devices:read"])));
        let sw = Switcher::spawn_with(
            arx,
            plugin_sdk_rs::PluginNotices::test_instance(),
            Duration::ZERO,
        );
        sw.command("a.b", json!({"on": true}));
        sw.drain(Duration::from_secs(2)).await;
        assert!(seen.lock().unwrap().is_empty());
        assert!(sw.notice().unwrap().message.contains(SCOPE));
    }

    #[tokio::test]
    async fn a_refused_key_is_said_and_retried_with_the_next_one() {
        let (bad, bad_seen) = mock(401, r#"{"error":"invalid key"}"#, Duration::ZERO).await;
        let (good, good_seen) = mock(202, "{}", Duration::ZERO).await;
        let (atx, arx) = watch::channel(Some(access(&bad, &["devices:command"])));
        let sw = Switcher::spawn_with(
            arx,
            plugin_sdk_rs::PluginNotices::test_instance(),
            Duration::ZERO,
        );
        sw.command("a.b", json!({"on": false}));
        sw.command("a.c", json!({"on": false}));
        sw.drain(Duration::from_secs(2)).await;
        // After the first refusal the key isn't tried again.
        assert_eq!(bad_seen.lock().unwrap().len(), 1);
        assert!(sw.notice().unwrap().message.contains("invalid key"));

        atx.send_replace(Some(access(&good, &["devices:command"])));
        until(|| good_seen.lock().unwrap().len() == 2).await;
        assert!(sw.notice().is_none());
    }

    #[tokio::test]
    async fn a_failed_command_is_left_to_the_controller() {
        let (url, seen) = mock(500, "{}", Duration::ZERO).await;
        let (_atx, arx) = watch::channel(Some(access(&url, &["devices:command"])));
        let sw = Switcher::spawn_with(
            arx,
            plugin_sdk_rs::PluginNotices::test_instance(),
            Duration::ZERO,
        );
        sw.command("a.b", json!({"on": true}));
        sw.command("a.b", json!({"on": false}));
        sw.drain(Duration::from_secs(2)).await;
        // Both tried, in order; nothing kept, no notice: the key works.
        let bodies: Vec<Value> = seen
            .lock()
            .unwrap()
            .iter()
            .map(|s| s.body.clone())
            .collect();
        assert_eq!(bodies, vec![json!({"on": true}), json!({"on": false})]);
        assert!(sw.notice().is_none());
    }
}
