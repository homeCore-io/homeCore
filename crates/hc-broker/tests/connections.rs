//! The real broker, with logins: [`Connections`] must list who is connected
//! and from where, and the deny list must refuse a login. Fails if a rumqttd
//! upgrade changes the log lines or spans the table is built from.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::Arc;
use std::time::Duration;

use hc_broker::{Broker, BrokerConfig, BrokerWatch, ClientAcl, DenyList, LiveLogins, Login};
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// An MQTT 3.1.1 CONNECT for `id` logging in as `id`/`pass`, clean session.
fn connect_packet(id: &str, pass: &str) -> Vec<u8> {
    let mut v = vec![0, 4, b'M', b'Q', b'T', b'T', 4, 0xC2, 0, 60];
    for s in [id, id, pass] {
        v.extend_from_slice(&(s.len() as u16).to_be_bytes());
        v.extend_from_slice(s.as_bytes());
    }
    let mut p = vec![0x10, v.len() as u8];
    p.extend(v);
    p
}

/// Connect, and whether the broker answered with a CONNACK.
fn connect(port: u16, id: &str, pass: &str) -> (TcpStream, bool) {
    // The broker binds on its own thread after `spawn` returns; under a
    // loaded test run that can take longer than spawn's short pause.
    let t = std::time::Instant::now();
    let mut s = loop {
        match TcpStream::connect(("127.0.0.1", port)) {
            Ok(s) => break s,
            Err(e) if t.elapsed() > Duration::from_secs(10) => panic!("broker not listening: {e}"),
            Err(_) => std::thread::sleep(Duration::from_millis(50)),
        }
    };
    s.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    s.write_all(&connect_packet(id, pass)).unwrap();
    let mut ack = [0u8; 4];
    let acked = s.read_exact(&mut ack).is_ok() && ack[0] == 0x20 && ack[3] == 0;
    (s, acked)
}

fn wait_for(mut f: impl FnMut() -> bool) -> bool {
    for _ in 0..100 {
        if f() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    false
}

#[test]
fn the_broker_lists_its_connections_and_refuses_the_denied() {
    let watch = BrokerWatch {
        deny: DenyList::protecting(["internal.core"]),
        ..Default::default()
    };
    // What hc-logging keeps whatever the level, over a quiet log.
    tracing_subscriber::registry()
        .with(tracing_subscriber::EnvFilter::new(
            "warn,rumqttd::router::routing=info,rumqttd::server::broker=debug",
        ))
        .with(watch.connections.layer())
        .init();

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
        live_logins: Some(LiveLogins(Arc::new(|_, _, pass| pass == "pw"))),
        watch: watch.clone(),
        ..Default::default()
    })
    .spawn()
    .unwrap();
    assert!(watch.deny.enforced());

    // A login, listed with its peer address and port.
    let (good, acked) = connect(port, "plugin.good", "pw");
    assert!(acked);
    let local = good.local_addr().unwrap();
    let conns = &watch.connections;
    assert!(wait_for(|| conns
        .live()
        .iter()
        .any(|c| c.client_id.as_deref() == Some("plugin.good"))));
    let c = conns
        .live()
        .into_iter()
        .find(|c| c.client_id.as_deref() == Some("plugin.good"))
        .unwrap();
    assert_eq!(c.peer, Some(local), "the peer is the connection's own");
    assert_eq!(c.user.as_deref(), Some("plugin.good"));
    assert_eq!(c.login, Some(Login::Accepted));
    assert_eq!(c.listener.as_deref(), Some("homecore-tcp"));

    // A wrong password: refused, and said so.
    let (_bad_pw, acked) = connect(port, "plugin.wrong", "nope");
    assert!(!acked);

    // A denied client id: refused, though its password is right.
    let entry = watch
        .deny
        .add(
            Some("plugin.bad".into()),
            None,
            chrono::Duration::minutes(5),
            None,
            None,
        )
        .unwrap();
    let (_bad, acked) = connect(port, "plugin.bad", "pw");
    assert!(!acked, "a denied client id is refused");
    assert!(wait_for(|| conns
        .recent()
        .iter()
        .any(|c| c.client_id.as_deref() == Some("plugin.bad"))));
    let recent = conns.recent();
    let bad = recent
        .iter()
        .find(|c| c.client_id.as_deref() == Some("plugin.bad"))
        .unwrap();
    assert_eq!(bad.login, Some(Login::Denied(entry.id.clone())));
    assert_eq!(
        bad.reason.as_deref(),
        Some("refused: on the broker's deny list")
    );
    assert_eq!(watch.deny.get(&entry.id).unwrap().refused, 1);
    let wrong = recent
        .iter()
        .find(|c| c.client_id.as_deref() == Some("plugin.wrong"))
        .unwrap();
    assert_eq!(wrong.login, Some(Login::Refused));

    // Refusing everything from this address leaves core's own client alone.
    watch
        .deny
        .add(
            None,
            Some(local.ip()),
            chrono::Duration::minutes(5),
            None,
            None,
        )
        .unwrap();
    let (_core, acked) = connect(port, "internal.core", "core-pw");
    assert!(acked, "core's own client is never refused");
    let (_other, acked) = connect(port, "plugin.other", "pw");
    assert!(!acked, "anything else from the address is");
    // The connection already up stays up.
    assert!(conns
        .live()
        .iter()
        .any(|c| c.client_id.as_deref() == Some("plugin.good")));

    // Knocked off: the older connection under one id is dropped and says why.
    watch.deny.list().iter().for_each(|e| {
        watch.deny.remove(&e.id);
    });
    let (_first, acked) = connect(port, "plugin.twice", "pw");
    assert!(acked);
    let (_second, acked) = connect(port, "plugin.twice", "pw");
    assert!(acked);
    assert!(wait_for(|| conns
        .recent()
        .iter()
        .any(|c| c.client_id.as_deref() == Some("plugin.twice"))));
    let knocked = conns
        .recent()
        .into_iter()
        .find(|c| c.client_id.as_deref() == Some("plugin.twice"))
        .unwrap();
    assert!(knocked.replaced);
    assert!(knocked.reason.unwrap().starts_with("knocked off"));
    assert_eq!(
        conns
            .live()
            .iter()
            .filter(|c| c.client_id.as_deref() == Some("plugin.twice"))
            .count(),
        1
    );
}
