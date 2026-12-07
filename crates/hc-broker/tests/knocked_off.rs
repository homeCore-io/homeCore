//! The real broker, knocking a connection off: [`KnockedOff`] must hear of
//! it. Fails if a rumqttd upgrade changes the log line or span it relies on.

use std::io::{Read, Write};
use std::time::Duration;

use hc_broker::{Broker, BrokerConfig, KnockedOff};
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// An MQTT 3.1.1 CONNECT for `id`, clean session.
fn connect_packet(id: &str) -> Vec<u8> {
    let mut v = vec![0, 4, b'M', b'Q', b'T', b'T', 4, 0x02, 0, 60];
    v.extend_from_slice(&(id.len() as u16).to_be_bytes());
    v.extend_from_slice(id.as_bytes());
    let mut p = vec![0x10, v.len() as u8];
    p.extend(v);
    p
}

fn connect(port: u16, id: &str) -> std::net::TcpStream {
    // The broker binds on its own thread after `spawn` returns; under a
    // loaded test run that can take longer than spawn's short pause.
    let t = std::time::Instant::now();
    let mut s = loop {
        match std::net::TcpStream::connect(("127.0.0.1", port)) {
            Ok(s) => break s,
            Err(e) if t.elapsed() > std::time::Duration::from_secs(10) => {
                panic!("broker not listening: {e}")
            }
            Err(_) => std::thread::sleep(std::time::Duration::from_millis(50)),
        }
    };
    s.write_all(&connect_packet(id)).unwrap();
    let mut ack = [0u8; 4];
    s.read_exact(&mut ack).unwrap();
    assert_eq!(ack[0], 0x20, "CONNACK");
    s
}

#[test]
fn a_second_connection_under_the_same_id_is_heard_of() {
    let knocked = KnockedOff::new();
    tracing_subscriber::registry()
        .with(tracing_subscriber::EnvFilter::new("info"))
        .with(knocked.layer())
        .init();

    let port = free_port();
    Broker::new(BrokerConfig {
        host: "127.0.0.1".into(),
        port,
        v5_port: None,
        ..Default::default()
    })
    .spawn()
    .unwrap();

    let _first = connect(port, "plugin.twice");
    let _other = connect(port, "plugin.once");
    let _second = connect(port, "plugin.twice");

    let since = chrono::Utc::now() - chrono::Duration::minutes(1);
    for _ in 0..50 {
        if knocked.since(since).contains_key("plugin.twice") {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let seen = knocked.since(since);
    assert_eq!(seen.get("plugin.twice").map(|k| k.count), Some(1));
    assert!(!seen.contains_key("plugin.once"));
}
