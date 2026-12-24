//! Core's own devices are on MQTT like a plugin's (`hc_core::core_mqtt`):
//! their state, availability and schema retained on
//! `homecore/devices/core/<local id>/…`, every command answered on
//! `cmd/result`, their topics cleared when one is removed — and core doesn't
//! take its own publishes in again.
//!
//! Through the real embedded broker and the real kernel, the way a plugin
//! (hc-thermostat following a `core.switch_*`) sees it.

use anyhow::Result;
use hc_broker::{Broker, BrokerConfig};
use hc_core::command_confirm::{Resolution, Sent};
use hc_core::{Core, EventBus};
use hc_mqtt_client::{MqttClient, MqttClientConfig, PublishHandle};
use hc_state::StateStore;
use hc_types::device::DeviceState;
use hc_types::event::Event;
use rumqttc::{AsyncClient, MqttOptions, Packet, QoS};
use serde_json::{json, Value};
use std::time::Duration;
use tokio::sync::mpsc;

fn free_port() -> u16 {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    l.local_addr().unwrap().port()
}

const WAIT: Duration = Duration::from_secs(5);

struct House {
    port: u16,
    store: StateStore,
    pub_bus: EventBus,
    alerts: hc_core::alerts::AlertsHandle,
    core_publish: PublishHandle,
    _dir: tempfile::TempDir,
}

/// A broker, core connected to it with a switch, a timer, a threshold and
/// a manual mode of its own (and the two solar modes every house has).
async fn house() -> Result<House> {
    let port = free_port();
    Broker::new(BrokerConfig {
        host: "127.0.0.1".into(),
        port,
        v5_port: None,
        ..Default::default()
    })
    .spawn()?;
    tokio::time::sleep(Duration::from_millis(300)).await;

    let dir = tempfile::tempdir()?;
    let store = StateStore::open(
        dir.path().join("state.redb").to_str().unwrap(),
        dir.path().join("history.db").to_str().unwrap(),
    )
    .await?;
    let internal_bus = EventBus::new(4096);
    let pub_bus = EventBus::new(4096);
    {
        let bus = pub_bus.clone();
        store.on_change(move |e| {
            let _ = bus.publish(e);
        });
    }

    let glue = |id: &str, kind: &str, attrs: Value| {
        let mut d = DeviceState::new(id, id, "core.glue");
        d.device_type = Some(kind.into());
        d.available = true;
        for (k, v) in attrs.as_object().unwrap() {
            d.attributes.insert(k.clone(), v.clone());
        }
        d
    };
    store
        .upsert_device(&glue("core.switch_heat", "switch", json!({ "on": false })))
        .await?;
    store
        .upsert_device(&glue(
            "core.timer_tea",
            "timer",
            json!({ "state": "idle", "duration_secs": 240, "remaining_secs": 0, "repeat": false }),
        ))
        .await?;
    store
        .upsert_device(&glue(
            "core.threshold_hot",
            "threshold",
            json!({ "above": false, "threshold": 25.0 }),
        ))
        .await?;

    let modes = dir.path().join("modes.toml");
    hc_core::mode_manager::ensure_default_modes(&modes)?;
    hc_core::mode_manager::append_mode(
        &modes,
        hc_core::mode_manager::ModeConfig {
            id: "core.mode_guest".into(),
            name: "Guest".into(),
            kind: hc_core::mode_manager::ModeKind::Manual,
            on_event: None,
            off_event: None,
            on_offset_minutes: 0,
            off_offset_minutes: 0,
        },
    )?;

    let (client, mut mqtt_rx) = MqttClient::new(MqttClientConfig {
        broker_host: "127.0.0.1".into(),
        broker_port: port,
        client_id: "internal.core".into(),
        username: None,
        password: None,
    });
    let core_publish = client.publish_handle();
    {
        let bus = internal_bus.clone();
        tokio::spawn(async move {
            while let Ok(e) = mqtt_rx.recv().await {
                let _ = bus.publish(e);
            }
        });
    }
    let alerts = hc_core::alerts::AlertsHandle::new();
    Core::new(
        internal_bus,
        pub_bus.clone(),
        store.clone(),
        Some(core_publish.clone()),
    )
    .with_alerts(alerts.clone())
    .with_modes(modes)
    .with_startup_delay(0)
    .start(Vec::new())
    .await?;
    tokio::spawn(async move {
        let _ = client.run().await;
    });
    core_publish.wait_connected().await?;
    Ok(House {
        port,
        store,
        pub_bus,
        alerts,
        core_publish,
        _dir: dir,
    })
}

/// A plugin on the broker, hearing everything on core's branch:
/// (topic, payload, retained).
struct Plugin {
    client: AsyncClient,
    heard: mpsc::UnboundedReceiver<(String, Vec<u8>, bool)>,
    /// Heard and not yet asked for: retained messages come in no set order.
    stash: std::collections::VecDeque<(String, Vec<u8>, bool)>,
}

impl Plugin {
    async fn connect(port: u16, id: &str) -> Result<Self> {
        let mut opts = MqttOptions::new(id, "127.0.0.1", port);
        opts.set_keep_alive(Duration::from_secs(10));
        let (client, mut events) = AsyncClient::new(opts, 64);
        let (tx, heard) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            while let Ok(ev) = events.poll().await {
                if let rumqttc::Event::Incoming(Packet::Publish(p)) = ev {
                    let _ = tx.send((p.topic.clone(), p.payload.to_vec(), p.retain));
                }
            }
        });
        client
            .subscribe("homecore/devices/core/#", QoS::AtLeastOnce)
            .await?;
        Ok(Self {
            client,
            heard,
            stash: Default::default(),
        })
    }

    /// The next message on `topic`, within [`WAIT`].
    async fn next_on(&mut self, topic: &str) -> (Vec<u8>, bool) {
        if let Some(i) = self.stash.iter().position(|(t, _, _)| t == topic) {
            let (_, p, r) = self.stash.remove(i).unwrap();
            return (p, r);
        }
        tokio::time::timeout(WAIT, async {
            loop {
                let (t, p, r) = self.heard.recv().await.expect("plugin connection");
                if t == topic {
                    return (p, r);
                }
                self.stash.push_back((t, p, r));
            }
        })
        .await
        .unwrap_or_else(|_| panic!("nothing on {topic}"))
    }

    async fn json_on(&mut self, topic: &str) -> Value {
        let (p, _) = self.next_on(topic).await;
        serde_json::from_slice(&p).unwrap_or_else(|e| panic!("{topic}: {e}"))
    }

    /// A command to a core device, as a rule or the app sends it.
    async fn command(&self, local: &str, body: Value) {
        self.client
            .publish(
                format!("homecore/devices/core/{local}/cmd"),
                QoS::AtLeastOnce,
                false,
                serde_json::to_vec(&body).unwrap(),
            )
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn core_devices_are_retained_on_their_branch_from_the_start() -> Result<()> {
    let h = house().await?;
    // Connecting later, as a plugin started after core does: what it hears
    // is what the broker kept.
    tokio::time::sleep(Duration::from_millis(500)).await;
    let mut p = Plugin::connect(h.port, "thermostat-late").await?;
    let (state, retained) = p.next_on("homecore/devices/core/switch_heat/state").await;
    assert!(retained, "the state is retained");
    assert_eq!(
        serde_json::from_slice::<Value>(&state)?,
        json!({ "on": false })
    );
    let (online, retained) = p
        .next_on("homecore/devices/core/switch_heat/availability")
        .await;
    assert!(retained);
    assert_eq!(online, b"online");
    let schema = p.json_on("homecore/devices/core/switch_heat/schema").await;
    assert!(schema["attributes"]["on"].is_object(), "{schema}");
    let night = p.json_on("homecore/devices/core/mode_night/state").await;
    assert!(night["on"].is_boolean(), "a mode too: {night}");
    let timer = p.json_on("homecore/devices/core/timer_tea/state").await;
    assert_eq!(timer["state"], "idle");
    Ok(())
}

#[tokio::test]
async fn a_switch_command_changes_its_retained_state_and_is_answered() -> Result<()> {
    let h = house().await?;
    let mut p = Plugin::connect(h.port, "thermostat").await?;
    let mut changes = h.pub_bus.subscribe();
    let first = p.json_on("homecore/devices/core/switch_heat/state").await;
    assert_eq!(first, json!({ "on": false }));

    p.command("switch_heat", json!({ "action": "on" })).await;
    assert_eq!(
        p.json_on("homecore/devices/core/switch_heat/state").await,
        json!({ "on": true })
    );
    assert_eq!(
        p.json_on("homecore/devices/core/switch_heat/cmd/result")
            .await,
        json!({ "ok": true })
    );

    // A retained publish of its own, heard back, is not a second report:
    // one change, and the store keeps the command's provenance.
    tokio::time::sleep(Duration::from_millis(500)).await;
    let mut seen = 0;
    while let Ok(e) = changes.try_recv() {
        if let Event::DeviceStateChanged { device_id, .. } = e {
            if device_id == "core.switch_heat" {
                seen += 1;
            }
        }
    }
    assert_eq!(seen, 1, "one change, not re-ingested");
    let dev = h.store.get_device("core.switch_heat").await?.unwrap();
    assert_eq!(dev.attributes["on"], json!(true));

    // A command it doesn't take is answered too, with why.
    p.command("switch_heat", json!({ "action": "dim" })).await;
    let r = p
        .json_on("homecore/devices/core/switch_heat/cmd/result")
        .await;
    assert_eq!(r["ok"], false, "{r}");
    assert_eq!(r["code"], "bad_payload", "{r}");
    Ok(())
}

#[tokio::test]
async fn timer_mode_and_other_commands_are_answered() -> Result<()> {
    let h = house().await?;
    let mut p = Plugin::connect(h.port, "observer").await?;

    // A timer.
    p.command("timer_tea", json!({ "action": "pause" })).await;
    let r = p
        .json_on("homecore/devices/core/timer_tea/cmd/result")
        .await;
    assert_eq!(
        (r["ok"].clone(), r["code"].clone()),
        (json!(false), json!("invalid_state")),
        "{r}"
    );
    p.command("timer_tea", json!({ "action": "start" })).await;
    loop {
        let s = p.json_on("homecore/devices/core/timer_tea/state").await;
        if s["state"] == "running" {
            break;
        }
    }
    assert_eq!(
        p.json_on("homecore/devices/core/timer_tea/cmd/result")
            .await,
        json!({ "ok": true })
    );

    // A manual mode, and one that follows the sun.
    p.command("mode_guest", json!({ "action": "on" })).await;
    assert_eq!(
        p.json_on("homecore/devices/core/mode_guest/cmd/result")
            .await,
        json!({ "ok": true })
    );
    p.command("mode_night", json!({ "action": "on" })).await;
    let r = p
        .json_on("homecore/devices/core/mode_night/cmd/result")
        .await;
    assert_eq!(r["code"], "unsupported", "{r}");
    assert!(
        r["message"].as_str().unwrap().contains("follows the sun"),
        "{r}"
    );
    p.command("mode_nowhere", json!({ "action": "on" })).await;
    let r = p
        .json_on("homecore/devices/core/mode_nowhere/cmd/result")
        .await;
    assert_eq!(r["code"], "not_found", "{r}");

    // A device of a kind that takes no commands.
    p.command("threshold_hot", json!({ "action": "on" })).await;
    let r = p
        .json_on("homecore/devices/core/threshold_hot/cmd/result")
        .await;
    assert_eq!(r["code"], "unsupported", "{r}");
    Ok(())
}

#[tokio::test]
async fn a_removed_core_device_has_its_topics_cleared() -> Result<()> {
    let h = house().await?;
    let mut p = Plugin::connect(h.port, "observer").await?;
    p.next_on("homecore/devices/core/switch_heat/state").await;

    assert!(h.store.delete_device("core.switch_heat").await?);
    for kind in ["state", "availability", "schema"] {
        loop {
            let (payload, _) = p
                .next_on(&format!("homecore/devices/core/switch_heat/{kind}"))
                .await;
            if payload.is_empty() {
                break;
            }
        }
    }
    // A plugin connecting now hears nothing of it.
    tokio::time::sleep(Duration::from_millis(300)).await;
    let mut late = Plugin::connect(h.port, "late").await?;
    late.next_on("homecore/devices/core/timer_tea/state").await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    while let Ok(m) = late.heard.try_recv() {
        late.stash.push_back(m);
    }
    for (t, _, _) in &late.stash {
        assert!(!t.contains("switch_heat"), "{t} still retained");
    }
    Ok(())
}

/// A rule's command to a core device is held and confirmed by core's
/// answer, as a plugin's is; a failure comes back with core's words.
#[tokio::test]
async fn a_command_to_a_core_device_is_confirmed() -> Result<()> {
    let h = house().await?;
    let commands = h.alerts.commands().clone();
    let sent = |device: &str, command: Value| Sent {
        device_id: device.into(),
        device_name: None,
        plugin_id: "core.glue".into(),
        command,
        source: "rule".into(),
        source_id: None,
        correlation_id: None,
        command_id: None,
    };
    let heat = h.store.get_device("core.switch_heat").await?.unwrap();

    // Not a change core can see — only an answer can confirm it.
    let rx = commands
        .track(
            sent("core.switch_heat", json!({ "action": "on" })),
            Some(&heat.attributes),
        )
        .expect("held");
    h.core_publish
        .publish_command("core.switch_heat", br#"{"action":"on"}"#.to_vec())
        .await?;
    let r = tokio::time::timeout(WAIT, rx).await??;
    assert_eq!(r, Resolution::Confirmed);

    let rx = commands
        .track(sent("core.timer_tea", json!({ "action": "pause" })), None)
        .expect("held");
    h.core_publish
        .publish_command("core.timer_tea", br#"{"action":"pause"}"#.to_vec())
        .await?;
    match tokio::time::timeout(WAIT, rx).await?? {
        Resolution::Failed { code, message } => {
            assert_eq!(code.as_deref(), Some("invalid_state"));
            assert!(message.unwrap().contains("isn't running"));
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(commands.pending_count(), 0);

    // Named by its id, an answer settles its own command even with an older
    // one held: the older one is left alone.
    let older = commands
        .track(
            Sent {
                command_id: Some("older".into()),
                ..sent("core.switch_heat", json!({ "action": "off" }))
            },
            Some(&heat.attributes),
        )
        .expect("held");
    let named = commands
        .track(
            Sent {
                command_id: Some("named".into()),
                ..sent("core.switch_heat", json!({ "action": "on" }))
            },
            Some(&heat.attributes),
        )
        .expect("held");
    h.core_publish
        .publish_command(
            "core.switch_heat",
            br#"{"action":"on","_hc":{"command_id":"named"}}"#.to_vec(),
        )
        .await?;
    assert_eq!(
        tokio::time::timeout(WAIT, named).await??,
        Resolution::Confirmed
    );
    assert_eq!(commands.pending_count(), 1, "the older one is still held");
    drop(older);
    Ok(())
}
