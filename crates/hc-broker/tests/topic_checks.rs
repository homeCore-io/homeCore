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
