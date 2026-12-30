//! homeCore's device protocol on an MQTT session the plugin doesn't hand
//! over to [`PluginClient::run`](crate::PluginClient::run).
//!
//! Two ways, with the same behaviour as a plugin the SDK runs:
//!
//! - **The service drives its own session** ([`Session::attach`]): it owns
//!   the rumqttc client and event loop, and after every poll calls
//!   [`Session::after_poll`] with the event and the event loop.
//! - **The SDK drives the session, the service handles the messages**
//!   ([`PluginClient::start_mqtt`](crate::PluginClient::start_mqtt)): the SDK
//!   polls, reconnects and keeps the protocol, and hands each event on.
//!
//! Either way the session does what a plugin the SDK runs does: subscribe
//! again to what it tracks on every connect, say its alerts again, publish
//! its manifest, follow the house's time zone and location, say when the
//! broker refuses a login or a subscription, wait longer after a refused
//! login, send heartbeats with the plugin's notices and connection health,
//! and mark its devices offline when it stops. Publishing goes through a
//! [`DevicePublisher`], so the size check, device tracking and alerts are the
//! usual ones.

use crate::{
    after_failure, apply_house_topic, manifest_of, on_connect, spawn_heartbeat, stopping,
    telemetry, DevicePublisher, DeviceTrackerInner, PluginNotices,
};
use hc_types::alert::PluginAlertKind;
use hc_types::plugin_ui::PluginUi;
use rumqttc::{AsyncClient, ConnectionError, Event, Outgoing, Packet, Request};
use serde_json::Value;
use std::collections::{HashSet, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tracing::{info, warn};

/// What a plugin's manifest declares; see
/// [`ManagementHandle`](crate::ManagementHandle) for each part.
#[derive(Clone, Default)]
pub struct Manifest {
    pub capabilities: Option<hc_types::Capabilities>,
    pub config_schema: Option<Value>,
    pub config_descriptor: Option<Value>,
    pub alert_kinds: Vec<PluginAlertKind>,
    pub ui: Option<PluginUi>,
}

/// homeCore's protocol on a session the service drives itself. See the
/// module docs.
pub struct Session {
    publisher: DevicePublisher,
    notices: PluginNotices,
    manifest: Mutex<Option<(String, Value)>>,
    /// What a failed connection left unsent, for the next one. Fed by
    /// [`Session::after_poll`] only.
    unsent: Mutex<crate::unsent::Unsent>,
}

impl Session {
    /// Use homeCore's protocol on the service's own session. After every
    /// poll of its event loop, call [`after_poll`](Self::after_poll).
    ///
    /// Set `TCP_NODELAY` on that event loop
    /// (`rumqttc::NetworkOptions::set_tcp_nodelay`): without it, messages
    /// sent faster than ~20 a second wait in batches up to 40 ms apart.
    pub fn attach(client: AsyncClient, plugin_id: impl Into<String>) -> Self {
        let plugin_id = plugin_id.into();
        // Started by homeCore, it goes when homeCore does (see `supervised`).
        crate::supervised::watch(&plugin_id);
        let telemetry = telemetry::Telemetry::new();
        let notices = PluginNotices {
            inner: Arc::new(Mutex::new(Vec::new())),
            wake: telemetry.wake_handle(),
        };
        Self {
            publisher: DevicePublisher {
                client,
                plugin_id,
                subscriptions: Arc::new(Mutex::new(HashSet::new())),
                devices: Arc::new(Mutex::new(DeviceTrackerInner::default())),
                alerts: Arc::new(Mutex::new(Default::default())),
                telemetry,
            },
            notices,
            manifest: Mutex::new(None),
            unsent: Mutex::new(Default::default()),
        }
    }

    pub(crate) fn from_parts(publisher: DevicePublisher, notices: PluginNotices) -> Self {
        Self {
            publisher,
            notices,
            manifest: Mutex::new(None),
            unsent: Mutex::new(Default::default()),
        }
    }

    /// For registering devices, publishing their state and the rest.
    pub fn publisher(&self) -> DevicePublisher {
        self.publisher.clone()
    }

    /// The plugin's notices, shown on its page in homeCore.
    pub fn notices(&self) -> PluginNotices {
        self.notices.clone()
    }

    pub fn plugin_id(&self) -> &str {
        &self.publisher.plugin_id
    }

    /// Subscribe to one of the service's own topics on this session's
    /// client. **Every** subscribe on that client must go through here (or
    /// the publisher's `subscribe_*`): the broker answers each by packet id
    /// only, and the session matches answers to topics in the order it asked.
    /// One sent straight on the client shifts every answer after it, so a
    /// refusal is pinned on the wrong topic.
    ///
    /// Not asked again on reconnect; subscribe from your connect handling,
    /// as before.
    pub async fn subscribe(&self, topic: &str, qos: rumqttc::QoS) -> anyhow::Result<()> {
        let p = &self.publisher;
        p.telemetry
            .subscriptions
            .subscribe(&p.client, topic, qos)
            .await?;
        Ok(())
    }

    /// Declare the plugin's manifest: published now and on every connect.
    pub async fn set_manifest(&self, manifest: Manifest) -> anyhow::Result<()> {
        let built = manifest_of(
            self.plugin_id(),
            manifest.capabilities.as_ref(),
            manifest.config_schema.as_ref(),
            manifest.config_descriptor.as_ref(),
            &manifest.alert_kinds,
            manifest.ui.as_ref(),
        )
        .ok_or_else(|| anyhow::anyhow!("the manifest could not be serialised"))?;
        let (_, value) = &built;
        let topic = format!("homecore/plugins/{}/capabilities", self.plugin_id());
        let bytes = serde_json::to_vec(value)?;
        crate::check_fits(&topic, bytes.len())?;
        self.publisher
            .client
            .publish(&topic, rumqttc::QoS::AtLeastOnce, true, bytes)
            .await?;
        *self.manifest.lock().unwrap() = Some(built);
        Ok(())
    }

    /// Send heartbeats every `interval_secs` (and soon after a notice
    /// changes) until the client is gone. `version` is the plugin's own.
    pub fn start_heartbeat(&self, interval_secs: u64, version: Option<String>) {
        spawn_heartbeat(
            self.publisher.client.clone(),
            self.plugin_id().to_string(),
            version,
            Arc::clone(&self.publisher.devices),
            self.notices(),
            Arc::clone(&self.publisher.telemetry),
            interval_secs,
        );
    }

    /// Follow one poll of the session's event loop: call it after every
    /// `eventloop.poll().await`, with what the poll returned, before doing
    /// anything else with the event.
    ///
    /// This is [`observe`](Self::observe) plus the re-send: the publishes a
    /// failed connection took with it (sent and not acknowledged, or still
    /// queued) are held and sent again, oldest first, once the broker has
    /// accepted the next connection. `observe` cannot do that, since it is
    /// given the event loop's queue only to read: a service that drove its
    /// own loop lost a device's state or a command's result at every
    /// network hiccup, where a plugin the SDK runs did not.
    ///
    /// After a failed poll, returns how long to wait before polling again
    /// (longer after a refused login); a service that polls again at once
    /// reconnects in a tight loop.
    ///
    /// ```no_run
    /// # async fn run(session: plugin_sdk_rs::Session, mut eventloop: rumqttc::EventLoop) {
    /// loop {
    ///     let event = eventloop.poll().await;
    ///     let wait = session.after_poll(&event, &mut eventloop);
    ///     // ... the service's own handling of `event` ...
    ///     if let Some(wait) = wait {
    ///         tokio::time::sleep(wait).await;
    ///     }
    /// }
    /// # }
    /// ```
    pub fn after_poll(
        &self,
        event: &Result<Event, ConnectionError>,
        eventloop: &mut rumqttc::EventLoop,
    ) -> Option<Duration> {
        self.unsent
            .lock()
            .unwrap()
            .after_poll(self.plugin_id(), event, eventloop);
        self.observe(event, &eventloop.pending)
    }

    /// How many messages are held for a connection that is not there, and
    /// so are lost if the service stops now.
    pub(crate) fn stranded(&self) -> usize {
        self.unsent.lock().unwrap().stranded()
    }

    /// Follow one event of the session's event loop, without the re-send.
    /// `pending` is the event loop's `pending` queue as the event left it.
    ///
    /// **Call [`after_poll`](Self::after_poll) instead**, which does this
    /// and also sends again what a failed connection left unsent. This one
    /// can only read the queue, so with it those messages are lost when the
    /// connection fails. It stays for services written against it; never
    /// call both for the same event.
    ///
    /// After a failed poll, returns how long to wait before polling again
    /// (longer after a refused login); a service that polls again at once
    /// reconnects in a tight loop.
    pub fn observe(
        &self,
        event: &Result<Event, ConnectionError>,
        pending: &VecDeque<Request>,
    ) -> Option<Duration> {
        let p = &self.publisher;
        p.telemetry
            .on_subscriptions(&p.plugin_id, event, pending, &self.notices);
        match event {
            Ok(Event::Incoming(Packet::ConnAck(_))) => {
                info!(
                    plugin_id = %p.plugin_id,
                    "Plugin {} connected to the broker; subscribing to its topics again and republishing its alerts and capabilities",
                    p.plugin_id
                );
                p.telemetry
                    .on_connack(std::time::Instant::now(), &self.notices);
                tokio::spawn(on_connect(
                    p.plugin_id.clone(),
                    p.client.clone(),
                    Arc::clone(&p.telemetry),
                    Arc::clone(&p.subscriptions),
                    Arc::clone(&p.alerts),
                    self.manifest.lock().unwrap().clone(),
                    None,
                ));
                None
            }
            Ok(Event::Incoming(Packet::Publish(publish))) => {
                apply_house_topic(publish);
                None
            }
            Err(e) => Some(after_failure(&p.telemetry, &self.notices, &p.plugin_id, e)),
            Ok(_) => None,
        }
    }

    /// Mark this session's devices and the plugin offline, then disconnect.
    /// Keep polling the event loop until it reports the DISCONNECT sent.
    ///
    /// Messages a failed connection left unsent go out first when the
    /// session is connected (with [`after_poll`](Self::after_poll)): rumqttc
    /// sends them ahead of the goodbye. With no connection there is nobody
    /// to send them to; how many are given up is logged.
    pub async fn goodbye(&self) {
        self.say_stranded("is stopping");
        stopping::goodbye(
            self.publisher.client.clone(),
            self.plugin_id().to_string(),
            Arc::clone(&self.publisher.devices),
            None,
        )
        .await;
    }
}

impl Session {
    /// Say how many held messages a stop with no connection gives up. They
    /// used to go without a word.
    fn say_stranded(&self, why: &str) {
        let stranded = self.stranded();
        if stranded > 0 {
            warn!(
                plugin_id = %self.plugin_id(),
                abandoned = stranded,
                "Plugin {} {why} while not connected to the broker, with {stranded} messages its last connection failed with still waiting to be sent again. They are given up: homeCore does not get them, and the plugin reports its devices' state afresh when it next starts",
                self.plugin_id()
            );
        }
    }
}

/// A device command, from a message on its command topic
/// (`homecore/devices/<instance>/<local id>/cmd`): the device id and the
/// command. `None` for any other message. A command that isn't JSON, and a
/// message under `homecore/devices/` that isn't a device topic (the flat
/// `homecore/devices/<id>/cmd` of homeCore before 0.3), are said with a
/// warning.
pub fn command_of(publish: &rumqttc::Publish) -> Option<(String, Value)> {
    let Some(t) = hc_types::device_id::parse_device_topic(&publish.topic) else {
        crate::not_a_device_topic(&publish.topic);
        return None;
    };
    if t.kind != "cmd" || replayed_command(publish) {
        return None;
    }
    match serde_json::from_slice(&publish.payload) {
        Ok(command) => Some((t.device_id(), command)),
        Err(e) => {
            warn!(
                topic = %publish.topic,
                error = %e,
                "Ignoring a command on {}: the payload is not JSON ({e}). The device was not told anything; whoever sent it must send a JSON object",
                publish.topic
            );
            None
        }
    }
}

/// Whether a message on a command topic is one the broker kept and sent
/// again because this plugin subscribed, at start or after a reconnect. Says
/// so with a warning.
///
/// A command is for now: homeCore never keeps one. But a rule's MQTT step, or
/// any other client, can publish one retained, and it was then run again at
/// every reconnect and every start of the plugin: a garage door that toggled
/// each time. The broker marks only that replay as retained, never a command
/// as it is sent, so nothing live is dropped.
pub(crate) fn replayed_command(publish: &rumqttc::Publish) -> bool {
    if publish.retain {
        warn!(
            topic = %publish.topic,
            "Not running the command on {}: it is a retained message, kept by the broker and sent again because this plugin subscribed, not a command sent now. Whoever published it retained should clear the topic (an empty retained message) and send commands unretained",
            publish.topic
        );
    }
    publish.retain
}

/// A session the SDK drives: see
/// [`PluginClient::start_mqtt`](crate::PluginClient::start_mqtt).
pub struct MqttDriver {
    task: tokio::task::JoinHandle<()>,
    connected: tokio::sync::watch::Receiver<bool>,
    session: Arc<Session>,
    /// Holds the plugin id for this broker while the session runs.
    _live: Option<telemetry::LiveIdGuard>,
}

impl MqttDriver {
    pub(crate) fn start(
        session: Session,
        mut eventloop: rumqttc::EventLoop,
        live: Option<telemetry::LiveIdGuard>,
        mut on_event: impl FnMut(Result<Event, ConnectionError>) + Send + 'static,
    ) -> Self {
        let session = Arc::new(session);
        let (online, connected) = tokio::sync::watch::channel(false);
        let s = Arc::clone(&session);
        let task = tokio::spawn(async move {
            loop {
                let event = eventloop.poll().await;
                // First: it also sends again what a failed connection left.
                let wait = s.after_poll(&event, &mut eventloop);
                match &event {
                    Ok(Event::Incoming(Packet::ConnAck(_))) => {
                        online.send_replace(true);
                    }
                    Err(_) => {
                        online.send_if_modified(|v| std::mem::replace(v, false));
                    }
                    _ => {}
                }
                let disconnecting = matches!(event, Ok(Event::Outgoing(Outgoing::Disconnect)));
                on_event(event);
                if disconnecting {
                    // One more turn so the write is flushed, then stop.
                    let _ =
                        tokio::time::timeout(Duration::from_millis(100), eventloop.poll()).await;
                    online.send_replace(false);
                    break;
                }
                if let Some(wait) = wait {
                    tokio::time::sleep(wait).await;
                }
            }
        });
        Self {
            task,
            connected,
            session,
            _live: live,
        }
    }

    /// The session: its publisher, notices, manifest and heartbeat.
    pub fn session(&self) -> &Session {
        &self.session
    }

    /// Whether the session is connected, updated on every connect and drop.
    pub fn connected(&self) -> tokio::sync::watch::Receiver<bool> {
        self.connected.clone()
    }

    /// Mark the devices and the plugin offline, disconnect, and wait for the
    /// session to end — at most the SDK's stop deadline, so an unreachable
    /// broker can't hold up the service's shutdown.
    pub async fn shutdown(mut self) {
        let online = *self.connected.borrow();
        if online {
            let session = Arc::clone(&self.session);
            let task = &mut self.task;
            let finished = tokio::time::timeout(stopping::DEADLINE, async {
                session.goodbye().await;
                let _ = task.await;
            })
            .await;
            if finished.is_ok() {
                return;
            }
            // It used to end here without a word.
            let waiting = self.session.unsent.lock().unwrap().waiting();
            warn!(
                plugin_id = %self.session.plugin_id(),
                unsent = waiting,
                "Plugin {} could not finish marking its devices offline and disconnecting within 1.8 s of being asked to stop; ending its session anyway. Devices not yet marked keep their last availability, and {waiting} messages held from a failed connection were not sent again",
                self.session.plugin_id()
            );
        } else {
            self.session.say_stranded("was asked to stop");
        }
        self.task.abort();
        let _ = (&mut self.task).await;
    }
}

impl Drop for MqttDriver {
    fn drop(&mut self) {
        self.task.abort();
    }
}

#[cfg(test)]
// The tests build rumqttc's own `poll` result, whose error is large.
#[allow(clippy::result_large_err)]
mod tests {
    use super::*;
    use rumqttc::{ConnAck, ConnectReturnCode, QoS};
    use serde_json::json;

    fn captured(plugin_id: &str) -> (Session, flume::Receiver<Request>) {
        let (tx, rx) = flume::unbounded();
        (
            Session::attach(AsyncClient::from_senders(tx), plugin_id),
            rx,
        )
    }

    fn published(rx: &flume::Receiver<Request>) -> Vec<rumqttc::Publish> {
        rx.try_iter()
            .filter_map(|r| match r {
                Request::Publish(p) => Some(p),
                _ => None,
            })
            .collect()
    }

    /// The contract on a session the service drives: what goes out, where,
    /// retained or not, at what QoS.
    #[tokio::test]
    async fn an_attached_session_speaks_the_device_protocol() {
        let (session, rx) = captured("plugin.example");
        let p = session.publisher();
        p.register_device_full("example.tv", "TV", Some("media_player"), None, None)
            .await
            .unwrap();
        p.publish_state("example.tv", &json!({"muted": false}))
            .await
            .unwrap();
        p.publish_availability("example.tv", true).await.unwrap();
        session
            .set_manifest(Manifest {
                config_schema: Some(json!({"type": "object"})),
                ..Default::default()
            })
            .await
            .unwrap();
        let out: Vec<(String, bool, QoS)> = published(&rx)
            .into_iter()
            .map(|m| (m.topic, m.retain, m.qos))
            .collect();
        assert_eq!(
            out,
            [
                (
                    "homecore/plugins/plugin.example/register".to_string(),
                    false,
                    QoS::AtLeastOnce
                ),
                (
                    "homecore/devices/example/tv/state".into(),
                    true,
                    QoS::AtLeastOnce
                ),
                (
                    "homecore/devices/example/tv/availability".into(),
                    true,
                    QoS::AtLeastOnce
                ),
                (
                    "homecore/plugins/plugin.example/capabilities".into(),
                    true,
                    QoS::AtLeastOnce
                ),
            ]
        );
    }

    /// A manifest declared on a session carries the config schema, as a
    /// managed plugin's does (PR #56's sent the bare capabilities).
    #[tokio::test]
    async fn the_manifest_carries_the_config_schema() {
        let (session, rx) = captured("plugin.example");
        session
            .set_manifest(Manifest {
                config_schema: Some(json!({"type": "object", "title": "Settings"})),
                ..Default::default()
            })
            .await
            .unwrap();
        let m = published(&rx).pop().unwrap();
        let v: Value = serde_json::from_slice(&m.payload).unwrap();
        assert_eq!(v["plugin_id"], "plugin.example");
        assert_eq!(v["config_schema"]["title"], "Settings");
    }

    /// On connect it subscribes again to what it tracks and publishes its
    /// manifest; after a failure it says how long to wait.
    #[tokio::test]
    async fn a_connect_restores_the_session_and_a_failure_says_how_long_to_wait() {
        let (session, rx) = captured("plugin.example");
        session
            .publisher()
            .subscribe_commands("example.tv")
            .await
            .unwrap();
        session.set_manifest(Manifest::default()).await.unwrap();
        while rx.try_recv().is_ok() {}
        let connack = Ok(Event::Incoming(Packet::ConnAck(ConnAck {
            session_present: false,
            code: ConnectReturnCode::Success,
        })));
        assert_eq!(session.observe(&connack, &VecDeque::new()), None);
        tokio::time::sleep(Duration::from_millis(50)).await;
        let requests: Vec<Request> = rx.try_iter().collect();
        assert!(requests.iter().any(|r| matches!(r,
            Request::Subscribe(s) if s.filters.iter().any(|f| f.path == "homecore/devices/example/tv/cmd"))));
        assert!(requests.iter().any(|r| matches!(r,
            Request::Publish(p) if p.topic == "homecore/plugins/plugin.example/capabilities")));

        let failed = Err(ConnectionError::MqttState(
            rumqttc::StateError::AwaitPingResp,
        ));
        assert_eq!(
            session.observe(&failed, &VecDeque::new()),
            Some(Duration::from_secs(2))
        );
    }

    /// A service that polls its own event loop called `observe`, which is
    /// given the loop's queue only to read: the publishes a failed
    /// connection took with it were emptied by rumqttc on the next connect
    /// and never reached homeCore. `after_poll` takes them out when the poll
    /// fails and puts them back once the broker has accepted the connection.
    #[tokio::test]
    async fn a_service_driving_its_own_loop_gets_its_unsent_messages_sent_again() {
        let (session, _rx) = captured("plugin.example");
        let mut opts = rumqttc::MqttOptions::new("plugin.example", "127.0.0.1", 1);
        opts.set_clean_session(true);
        let mut eventloop = rumqttc::EventLoop::new(opts, 8);
        let mut state =
            rumqttc::Publish::new("homecore/devices/example/tv/state", QoS::AtLeastOnce, "{}");
        state.retain = true;
        state.pkid = 4;
        eventloop.pending.push_back(Request::Publish(state));

        let failed = Err(ConnectionError::MqttState(
            rumqttc::StateError::AwaitPingResp,
        ));
        assert_eq!(
            session.after_poll(&failed, &mut eventloop),
            Some(Duration::from_secs(2)),
            "it still says how long to wait"
        );
        assert!(eventloop.pending.is_empty(), "taken out of rumqttc's reach");
        assert_eq!(session.stranded(), 1);

        // rumqttc empties `pending` as the new session starts; then:
        let connack = Ok(Event::Incoming(Packet::ConnAck(ConnAck {
            session_present: false,
            code: ConnectReturnCode::Success,
        })));
        assert_eq!(session.after_poll(&connack, &mut eventloop), None);
        assert!(
            matches!(eventloop.pending.front(), Some(Request::Publish(p))
                if p.topic == "homecore/devices/example/tv/state" && p.pkid == 0),
            "{:?}",
            eventloop.pending
        );
        assert_eq!(session.stranded(), 0, "connected: sent before any goodbye");
    }

    #[test]
    fn a_command_is_read_from_its_topic() {
        let publish = |topic: &str, payload: &[u8]| {
            rumqttc::Publish::new(topic, QoS::AtLeastOnce, payload.to_vec())
        };
        assert_eq!(
            command_of(&publish("homecore/devices/roku/tv/cmd", br#"{"on":true}"#)),
            Some(("roku.tv".into(), json!({"on": true})))
        );
        // Another kind of message for the device is not a command.
        assert_eq!(
            command_of(&publish("homecore/devices/roku/tv/state", b"{}")),
            None
        );
        // Nor is one that isn't JSON.
        assert_eq!(
            command_of(&publish("homecore/devices/roku/tv/cmd", b"on")),
            None
        );
        // The flat topics of homeCore before 0.3 are not device topics: a
        // message on one is ignored (with a warning), whatever its id.
        assert_eq!(
            command_of(&publish("homecore/devices/tv/cmd", br#"{"on":true}"#)),
            None
        );
        assert_eq!(
            command_of(&publish("homecore/devices/roku.tv/cmd", br#"{"on":true}"#)),
            None
        );
    }

    /// A command published retained (by a rule's MQTT step, say) came back
    /// from the broker at every subscribe, so it ran again each time the
    /// plugin reconnected or started.
    #[test]
    fn a_retained_command_replayed_at_subscribe_is_not_run() {
        let mut publish = rumqttc::Publish::new(
            "homecore/devices/garage/door/cmd",
            QoS::AtLeastOnce,
            br#"{"action":"toggle"}"#.to_vec(),
        );
        assert!(!replayed_command(&publish));
        assert!(command_of(&publish).is_some(), "sent now: run");
        publish.retain = true;
        assert!(replayed_command(&publish));
        assert_eq!(command_of(&publish), None, "kept and sent again: not run");
    }
}
