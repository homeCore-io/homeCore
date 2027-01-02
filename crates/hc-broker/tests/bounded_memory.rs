//! What the broker keeps of messages already delivered is bounded.
//!
//! rumqttd keeps a log of messages per subscription filter and drops the
//! oldest only past a limit. With that limit at 1 GB a filter, a house's
//! homeCore grew by every message published, for days. Counted here in bytes
//! allocated, not resident memory, so the allocator's habits don't matter.

#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::print_stdout,
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss,
    reason = "test code: a failure is a failed test"
)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use hc_broker::{Broker, BrokerConfig};
use rumqttc::{AsyncClient, Event, EventLoop, MqttOptions, Packet, QoS};

struct Counting;

static LIVE: AtomicI64 = AtomicI64::new(0);

// SAFETY: every call is passed to the system allocator unchanged.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        LIVE.fetch_add(l.size() as i64, Ordering::Relaxed);
        unsafe { System.alloc(l) }
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        LIVE.fetch_sub(l.size() as i64, Ordering::Relaxed);
        unsafe { System.dealloc(p, l) }
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

const MB: i64 = 1024 * 1024;

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

async fn client(port: u16, id: &str) -> (AsyncClient, EventLoop) {
    let mut o = MqttOptions::new(id, "127.0.0.1", port);
    o.set_keep_alive(Duration::from_secs(30));
    let (c, mut ev) = AsyncClient::new(o, 64);
    let t = std::time::Instant::now();
    loop {
        match ev.poll().await {
            Ok(Event::Incoming(Packet::ConnAck(_))) => return (c, ev),
            Ok(_) => {}
            Err(e) => {
                assert!(t.elapsed() < Duration::from_secs(10), "{id}: {e}");
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
    }
}

/// Subscribes to `filter`, and counts the messages heard, which must carry
/// the numbers 0, 1, 2, … in order: none lost, none twice.
async fn subscriber(port: u16, id: &str, filter: &str, qos: QoS) -> Arc<AtomicUsize> {
    let (c, mut ev) = client(port, id).await;
    c.subscribe(filter, qos).await.unwrap();
    loop {
        if let Event::Incoming(Packet::SubAck(_)) = ev.poll().await.unwrap() {
            break;
        }
    }
    let heard = Arc::new(AtomicUsize::new(0));
    let count = heard.clone();
    tokio::spawn(async move {
        let _stay = c;
        while let Ok(e) = ev.poll().await {
            if let Event::Incoming(Packet::Publish(p)) = e {
                let n = u64::from_be_bytes(p.payload[..8].try_into().unwrap());
                assert_eq!(n as usize, count.load(Ordering::SeqCst), "{}", p.topic);
                count.fetch_add(1, Ordering::SeqCst);
            }
        }
    });
    heard
}

async fn reaches(heard: &AtomicUsize, n: usize) {
    let t = std::time::Instant::now();
    while heard.load(Ordering::SeqCst) < n {
        assert!(
            t.elapsed() < Duration::from_secs(30),
            "{} of {n} messages arrived",
            heard.load(Ordering::SeqCst)
        );
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn delivered_messages_are_not_kept_for_good() {
    let port = free_port();
    let broker = Broker::new(BrokerConfig {
        host: "127.0.0.1".into(),
        port,
        v5_port: None,
        ..Default::default()
    });
    broker.spawn().unwrap();

    // As homeCore itself hears everything, and a plugin its own commands.
    let reports = subscriber(port, "core", "homecore/devices/#", QoS::AtMostOnce).await;
    let commands = subscriber(port, "plugin", "homecore/cmd/#", QoS::AtLeastOnce).await;

    let (publisher, mut ev) = client(port, "publisher").await;
    tokio::spawn(async move { while ev.poll().await.is_ok() {} });

    // 64 MB of reports of 1 KB, a small command after every fourth, for which
    // the broker must not keep the reports it arrived with.
    let before = LIVE.load(Ordering::SeqCst);
    let (total, mut sent_commands) = (64 * 1024_usize, 0_usize);
    for n in 0..total {
        let mut report = vec![b'x'; 1024];
        report[..8].copy_from_slice(&(n as u64).to_be_bytes());
        publisher
            .publish("homecore/devices/a/b/state", QoS::AtMostOnce, false, report)
            .await
            .unwrap();
        if n % 4 == 0 {
            publisher
                .publish(
                    "homecore/cmd/a",
                    QoS::AtLeastOnce,
                    false,
                    (sent_commands as u64).to_be_bytes(),
                )
                .await
                .unwrap();
            sent_commands += 1;
        }
        // A reader that keeps up, as real ones do.
        if n % 1000 == 999 {
            reaches(&reports, n + 1).await;
        }
    }
    reaches(&reports, total).await;
    reaches(&commands, sent_commands).await;

    let kept = LIVE.load(Ordering::SeqCst) - before;
    println!("{} KB kept after 64 MB delivered", kept / 1024);
    assert!(
        kept < 24 * MB,
        "the broker still holds {} MB of messages it has delivered",
        kept / MB
    );
}
