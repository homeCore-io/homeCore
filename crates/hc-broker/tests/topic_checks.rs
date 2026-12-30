//! The real broker checking a login's topics: a publish it may not make is
//! dropped, a subscription it may not make is refused, a will on a topic it
//! may not use is never sent, and a `[[broker.clients]]` entry is unrestricted.

use std::sync::Arc;
use std::time::Duration;

use hc_broker::{Access, Broker, BrokerConfig, ClientAcl, LiveLogins, TopicChecks};
use rumqttc::{
    AsyncClient, Event, EventLoop, LastWill, MqttOptions, Packet, QoS, SubscribeReasonCode,
};

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

async fn client(
    port: u16,
    id: &str,
    pass: &str,
    will: Option<LastWill>,
) -> (AsyncClient, EventLoop) {
    let mut o = MqttOptions::new(id, "127.0.0.1", port);
    o.set_credentials(id, pass);
    o.set_keep_alive(Duration::from_secs(5));
    if let Some(w) = will {
        o.set_last_will(w);
    }
    let (c, mut ev) = AsyncClient::new(o, 64);
    let t = std::time::Instant::now();
    loop {
        match tokio::time::timeout(Duration::from_secs(5), ev.poll()).await {
            Ok(Ok(Event::Incoming(Packet::ConnAck(_)))) => break,
            Ok(Ok(_)) => {}
            Ok(Err(_)) if t.elapsed() < Duration::from_secs(10) => {
                tokio::time::sleep(Duration::from_millis(50)).await
            }
            other => panic!("{id} did not connect: {other:?}"),
        }
    }
    (c, ev)
}

/// Every publish `ev` hears within `wait`, by topic.
async fn heard(ev: &mut EventLoop, wait: Duration) -> Vec<String> {
    let mut out = Vec::new();
    let end = tokio::time::Instant::now() + wait;
    while let Ok(Ok(e)) = tokio::time::timeout_at(end, ev.poll()).await {
        if let Event::Incoming(Packet::Publish(p)) = e {
            out.push(p.topic);
        }
    }
    out
}

#[tokio::test(flavor = "multi_thread")]
async fn a_login_core_made_uses_only_the_topics_it_may() {
    let port = free_port();
    Broker::new(BrokerConfig {
        host: "127.0.0.1".into(),
        port,
        v5_port: None,
        clients: vec![ClientAcl {
            client_id: "internal.core".into(),
            password: "core-pw".into(),
            allow_pub: vec![],
            allow_sub: vec![],
        }],
        live_logins: Some(LiveLogins(Arc::new(|_, user, pass| {
            matches!(user, "plugin.hue" | "plugin.wled") && pass == "p"
        }))),
        // A plugin may use only `homecore/plugins/<itself>/…`.
        topic_checks: Some(TopicChecks(Arc::new(|user, topic, _access: Access| {
            topic.starts_with(&format!("homecore/plugins/{user}/"))
        }))),
        ..Default::default()
    })
    .spawn()
    .unwrap();

    let (core, mut core_ev) = client(port, "internal.core", "core-pw", None).await;
    core.subscribe("#", QoS::AtLeastOnce).await.unwrap();
    // Its SUBACK, then nothing yet.
    heard(&mut core_ev, Duration::from_millis(300)).await;

    let will = LastWill::new(
        "homecore/plugins/plugin.wled/status",
        "offline",
        QoS::AtLeastOnce,
        false,
    );
    let (hue, mut hue_ev) = client(port, "plugin.hue", "p", Some(will)).await;

    // Its own topic goes through; another plugin's is dropped, and it stays
    // connected to say so.
    hue.publish(
        "homecore/plugins/plugin.hue/register",
        QoS::AtLeastOnce,
        false,
        "a",
    )
    .await
    .unwrap();
    hue.publish(
        "homecore/plugins/plugin.wled/register",
        QoS::AtLeastOnce,
        false,
        "b",
    )
    .await
    .unwrap();
    hue.publish(
        "homecore/plugins/plugin.hue/status",
        QoS::AtLeastOnce,
        false,
        "c",
    )
    .await
    .unwrap();
    // A subscription it may not make is answered with failure.
    hue.subscribe("homecore/plugins/plugin.wled/#", QoS::AtLeastOnce)
        .await
        .unwrap();
    hue.subscribe("homecore/plugins/plugin.hue/#", QoS::AtLeastOnce)
        .await
        .unwrap();
    let mut codes = Vec::new();
    let end = tokio::time::Instant::now() + Duration::from_secs(3);
    while codes.len() < 2 {
        match tokio::time::timeout_at(end, hue_ev.poll()).await {
            Ok(Ok(Event::Incoming(Packet::SubAck(ack)))) => codes.extend(ack.return_codes),
            Ok(Ok(_)) => {}
            other => panic!("no SUBACKs: {other:?}"),
        }
    }
    assert_eq!(codes[0], SubscribeReasonCode::Failure);
    assert!(matches!(codes[1], SubscribeReasonCode::Success(_)));

    let topics = heard(&mut core_ev, Duration::from_millis(500)).await;
    assert_eq!(
        topics,
        [
            "homecore/plugins/plugin.hue/register",
            "homecore/plugins/plugin.hue/status"
        ]
    );

    // Its will was on another plugin's topic: dropped at connect, so losing
    // the connection sends nothing.
    drop(hue_ev);
    drop(hue);
    let topics = heard(&mut core_ev, Duration::from_secs(8)).await;
    assert!(
        !topics.iter().any(|t| t.contains("plugin.wled")),
        "{topics:?}"
    );

    // A will on its own topic is sent: wills do fire here.
    let own = LastWill::new(
        "homecore/plugins/plugin.wled/status",
        "offline",
        QoS::AtLeastOnce,
        false,
    );
    let (wled, wled_ev) = client(port, "plugin.wled", "p", Some(own)).await;
    drop(wled_ev);
    drop(wled);
    let topics = heard(&mut core_ev, Duration::from_secs(8)).await;
    assert_eq!(topics, ["homecore/plugins/plugin.wled/status"]);

    // homeCore's own client is unrestricted.
    core.publish(
        "homecore/plugins/plugin.wled/x",
        QoS::AtLeastOnce,
        false,
        "d",
    )
    .await
    .unwrap();
    let topics = heard(&mut core_ev, Duration::from_millis(500)).await;
    assert_eq!(topics, ["homecore/plugins/plugin.wled/x"]);
}

/// A login connecting as `client_id` and keeping its session, and whether
/// the broker said it had one saved.
async fn keeping_session(
    port: u16,
    client_id: &str,
    user: &str,
    pass: &str,
) -> (AsyncClient, EventLoop, bool) {
    let mut o = MqttOptions::new(client_id, "127.0.0.1", port);
    o.set_credentials(user, pass);
    o.set_clean_session(false);
    o.set_keep_alive(Duration::from_secs(5));
    let (c, mut ev) = AsyncClient::new(o, 64);
    let t = std::time::Instant::now();
    loop {
        match tokio::time::timeout(Duration::from_secs(5), ev.poll()).await {
            Ok(Ok(Event::Incoming(Packet::ConnAck(ack)))) => return (c, ev, ack.session_present),
            Ok(Ok(_)) => {}
            Ok(Err(_)) if t.elapsed() < Duration::from_secs(10) => {
                tokio::time::sleep(Duration::from_millis(50)).await
            }
            other => panic!("{user} did not connect as {client_id}: {other:?}"),
        }
    }
}

/// The broker keeps a session under its client id alone. A plugin that
/// connected with a device's client id was handed the device's saved session
/// and, with it, messages on topics it may not subscribe to, without ever
/// asking for them. The device itself still gets its session back.
#[tokio::test(flavor = "multi_thread")]
async fn a_saved_session_is_not_handed_to_a_login_that_may_not_have_its_topics() {
    let port = free_port();
    Broker::new(BrokerConfig {
        host: "127.0.0.1".into(),
        port,
        v5_port: None,
        clients: vec![ClientAcl {
            client_id: "internal.core".into(),
            password: "core-pw".into(),
            allow_pub: vec![],
            allow_sub: vec![],
        }],
        live_logins: Some(LiveLogins(Arc::new(|_, user, pass| {
            matches!(user, "shelly-login" | "plugin.hue") && pass == "p"
        }))),
        // A device login stays outside `homecore/`; a plugin has its own topics.
        topic_checks: Some(TopicChecks(Arc::new(
            |user, topic, _access: Access| match user {
                "shelly-login" => topic.starts_with("shellies/"),
                _ => topic.starts_with(&format!("homecore/plugins/{user}/")),
            },
        ))),
        ..Default::default()
    })
    .spawn()
    .unwrap();

    let (core, mut core_ev) = client(port, "internal.core", "core-pw", None).await;
    tokio::spawn(async move {
        loop {
            if core_ev.poll().await.is_err() {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
    });

    // The device subscribes, keeping its session, and goes away.
    let (device, mut device_ev, had) = keeping_session(port, "shelly-1", "shelly-login", "p").await;
    assert!(!had);
    device
        .subscribe("shellies/shelly-1/command", QoS::AtLeastOnce)
        .await
        .unwrap();
    heard(&mut device_ev, Duration::from_millis(500)).await;
    device.disconnect().await.unwrap();
    heard(&mut device_ev, Duration::from_millis(300)).await;
    drop(device_ev);

    // It comes back: its session, and what was sent meanwhile.
    core.publish("shellies/shelly-1/command", QoS::AtLeastOnce, false, "a")
        .await
        .unwrap();
    let (device, mut device_ev, had) = keeping_session(port, "shelly-1", "shelly-login", "p").await;
    assert!(had, "the device's own session was not kept");
    assert_eq!(
        heard(&mut device_ev, Duration::from_secs(1)).await,
        ["shellies/shelly-1/command"]
    );
    device.disconnect().await.unwrap();
    heard(&mut device_ev, Duration::from_millis(300)).await;
    drop(device_ev);

    // A plugin connects with the device's client id: no session, no messages.
    let (_plugin, mut plugin_ev, had) = keeping_session(port, "shelly-1", "plugin.hue", "p").await;
    assert!(!had, "the plugin was given the device's session");
    core.publish("shellies/shelly-1/command", QoS::AtLeastOnce, false, "b")
        .await
        .unwrap();
    let topics = heard(&mut plugin_ev, Duration::from_secs(2)).await;
    assert!(topics.is_empty(), "{topics:?}");
}
