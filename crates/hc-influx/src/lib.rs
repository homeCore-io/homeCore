//! `hc-influx` — InfluxDB v2 metrics exporter for homeCore device state.
//!
//! Subscribes to the public event bus, filters to `DeviceStateChanged`
//! events for devices the operator has opted in via
//! `[influx] include_devices`, transforms numeric and boolean
//! attributes to InfluxDB v2 line protocol, batches them with a
//! configurable flush interval and size cap, and POSTs to
//! `<url>/api/v2/write?org=<org>&bucket=<bucket>`.
//!
//! Schema (one measurement per attribute):
//!
//! ```text
//! temperature,device_id=...,area=...,plugin_id=...,device_type=... value=72.3 <ns_since_epoch>
//! ```
//!
//! See `config::InfluxConfig` for the full configuration surface.

pub mod config;
pub mod filter;
pub mod line_protocol;

use std::time::Duration;

use anyhow::Result;
use hc_types::event::Event;
use serde_json::Value;
use tokio::sync::{broadcast, mpsc};
use tokio::time::{interval, MissedTickBehavior};
use tracing::{debug, error, info, warn};

pub use config::InfluxConfig;
pub use filter::DeviceFilter;
pub use line_protocol::{build_point, DeviceTags};

/// Spawn the exporter task. Returns immediately.
///
/// `events` is a clone of the public event bus (`broadcast::Receiver<Event>`).
/// Only `device_id` is emitted as a tag — additional metadata (area,
/// plugin_id, device_type) lives in homeCore's state store and is best
/// joined externally rather than fetched per-event in the hot path.
pub fn spawn(
    config: InfluxConfig,
    events: broadcast::Receiver<Event>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        if let Err(e) = run(config, events).await {
            error!(
                error = %e,
                "InfluxDB export did not start because the [influx] settings are not usable: {e:#}. No device states are sent to InfluxDB; fix the settings and restart homeCore"
            );
        }
    })
}

/// Run loop. Splits into:
///   - subscriber: pulls Events, filters, formats lines, pushes onto channel
///   - writer:     drains channel into batches, flushes on size/time
///
/// They communicate via a bounded mpsc; if the writer falls behind (Influx
/// unreachable, slow network) the subscriber drops new points rather than
/// blocking the main event bus, warning once when it starts and saying how
/// many went when the writer catches up.
pub async fn run(config: InfluxConfig, mut events: broadcast::Receiver<Event>) -> Result<()> {
    config.validate()?;
    if !config.enabled {
        info!("InfluxDB export is off ([influx] enabled = false), so no device states are sent to InfluxDB");
        return Ok(());
    }

    let filter = DeviceFilter::from_patterns(&config.include_devices);
    if config.include_devices.is_empty() {
        warn!(
            "InfluxDB export is on but [influx] include_devices is empty, so no device is exported. \
             Add patterns like [\"sensor.*\"] or [\"*\"] to choose the devices to send."
        );
    }

    let (line_tx, line_rx) = mpsc::channel::<String>(config.channel_capacity);
    let writer = tokio::spawn(writer_loop(config.clone(), line_rx));

    let exclude: Vec<String> = config.exclude_attributes.clone();
    let export_bools = config.export_bools;

    info!(
        url = %config.url,
        bucket = %config.bucket,
        flush_secs = config.flush_interval_secs,
        batch = config.batch_size,
        patterns = config.include_devices.len(),
        "InfluxDB export started: device states matching {} include_devices patterns go to bucket {} at {}, in batches of up to {} every {}s",
        config.include_devices.len(),
        config.bucket,
        config.url,
        config.batch_size,
        config.flush_interval_secs
    );

    // Points dropped since the writer last kept up.
    let mut dropped: u64 = 0;

    loop {
        match events.recv().await {
            Ok(Event::DeviceStateChanged {
                timestamp,
                device_id,
                current,
                changed,
                ..
            }) => {
                if !filter.matches(&device_id) {
                    continue;
                }

                let tags = DeviceTags {
                    device_id: &device_id,
                    area: None,
                    plugin_id: None,
                    device_type: None,
                };

                // Only emit attributes whose values changed in this event.
                // Avoids re-publishing unchanged fields when one attribute
                // changes — keeps Influx writes proportional to actual
                // state churn.
                for attr in &changed {
                    if exclude.contains(attr) {
                        continue;
                    }
                    let Some(val) = current.get(attr) else {
                        continue;
                    };
                    if matches!(val, Value::Bool(_)) && !export_bools {
                        continue;
                    }
                    if let Some(line) = build_point(attr, &tags, val, timestamp) {
                        note_send(&mut dropped, line_tx.try_send(line).is_ok());
                    }
                }
            }
            Ok(_) => {
                // Other events not exported.
            }
            Err(broadcast::error::RecvError::Lagged(n)) => {
                warn!(
                    skipped = n,
                    "InfluxDB export fell behind homeCore's event bus and missed {n} events; those state changes are not in InfluxDB. Export carries on with the next event"
                );
            }
            Err(broadcast::error::RecvError::Closed) => {
                info!("InfluxDB export stopping: homeCore's event bus closed, as it does when homeCore shuts down. Points already queued are sent first");
                break;
            }
        }
    }

    drop(line_tx);
    let _ = writer.await;
    Ok(())
}

/// Count a point the full channel refused, and say so once when dropping
/// starts and once, with the total, when the writer keeps up again. A
/// warning per point flooded the log for as long as Influx was down.
/// Returns whether a line was logged.
fn note_send(dropped: &mut u64, sent: bool) -> bool {
    match (sent, *dropped) {
        (true, 0) => false,
        (true, n) => {
            *dropped = 0;
            warn!(
                dropped = n,
                "InfluxDB export caught up again; {n} points were dropped while it was behind and are not in InfluxDB"
            );
            true
        }
        (false, n) => {
            *dropped += 1;
            if n == 0 {
                warn!(
                    "InfluxDB export is behind: its queue is full, usually because InfluxDB is slow or unreachable. New points are dropped until it catches up; a count follows when it does"
                );
            }
            n == 0
        }
    }
}

async fn writer_loop(config: InfluxConfig, mut rx: mpsc::Receiver<String>) {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(15))
        .build()
        .unwrap_or_else(|_| reqwest::Client::new());

    let endpoint = format!(
        "{}/api/v2/write?org={}&bucket={}&precision=ns",
        config.url.trim_end_matches('/'),
        urlencode(&config.org),
        urlencode(&config.bucket),
    );

    // How many points wait for InfluxDB while it can't be reached: as many
    // as the queue behind this holds, and never less than one batch.
    let keep = config.channel_capacity.max(config.batch_size);
    let mut buf: Vec<String> = Vec::with_capacity(config.batch_size);
    let mut outage = Outage::default();
    let mut flush = interval(Duration::from_secs(config.flush_interval_secs));
    flush.set_missed_tick_behavior(MissedTickBehavior::Skip);

    loop {
        tokio::select! {
            line = rx.recv() => {
                match line {
                    Some(l) => {
                        buf.push(l);
                        // While InfluxDB is away the kept points are tried
                        // again at each flush, not at every new point.
                        if outage.failing {
                            outage.dropped += trim_oldest(&mut buf, keep);
                        } else if buf.len() >= config.batch_size {
                            send_batch(&client, &endpoint, &config.token, &mut buf, &mut outage, keep).await;
                        }
                    }
                    None => {
                        // Channel closed — final flush + exit.
                        if !buf.is_empty() {
                            send_batch(&client, &endpoint, &config.token, &mut buf, &mut outage, keep).await;
                        }
                        if !buf.is_empty() {
                            warn!(
                                count = buf.len(),
                                "InfluxDB export stopped with {} points it could not send; they are not in InfluxDB",
                                buf.len()
                            );
                        }
                        return;
                    }
                }
            }
            _ = flush.tick() => {
                if !buf.is_empty() {
                    send_batch(&client, &endpoint, &config.token, &mut buf, &mut outage, keep).await;
                }
            }
        }
    }
}

/// Whether InfluxDB is failing to take points, and how many were let go
/// meanwhile: said once when it starts and once, with the count, when a
/// batch gets through again.
#[derive(Default)]
struct Outage {
    failing: bool,
    dropped: u64,
}

/// Keep the newest `keep` lines, and say how many older ones went.
fn trim_oldest(buf: &mut Vec<String>, keep: usize) -> u64 {
    let over = buf.len().saturating_sub(keep);
    buf.drain(..over);
    over as u64
}

/// Whether sending the same points again can work: InfluxDB is busy, down or
/// restarting. Any other refusal is about the points or the settings, and
/// would be refused again for ever.
fn worth_retrying(status: reqwest::StatusCode) -> bool {
    status.is_server_error()
        || status == reqwest::StatusCode::TOO_MANY_REQUESTS
        || status == reqwest::StatusCode::REQUEST_TIMEOUT
}

/// Send what `buf` holds. Sent, or refused for good, it is emptied. When
/// InfluxDB can't be reached or is busy the points stay in `buf` (the newest
/// `keep` of them) for the next flush: they were dropped on any failure, so
/// a 20-second InfluxDB restart left a hole in every chart.
async fn send_batch(
    client: &reqwest::Client,
    endpoint: &str,
    token: &str,
    buf: &mut Vec<String>,
    outage: &mut Outage,
    keep: usize,
) {
    let body = buf.join("\n");
    let count = buf.len();

    let result = client
        .post(endpoint)
        .header("Authorization", format!("Token {token}"))
        .header("Content-Type", "text/plain; charset=utf-8")
        .body(body)
        .send()
        .await;

    let why = match result {
        Ok(resp) if resp.status().is_success() => {
            buf.clear();
            debug!(count, "hc-influx flushed batch");
            if outage.failing {
                let dropped = outage.dropped;
                info!(
                    count,
                    dropped,
                    "InfluxDB takes points again: the {count} kept while it was away are sent; {dropped} older ones did not fit and are not in InfluxDB"
                );
                *outage = Outage::default();
            }
            return;
        }
        Ok(resp) if !worth_retrying(resp.status()) => {
            let status = resp.status();
            let body = resp
                .text()
                .await
                .unwrap_or_else(|e| format!("(its answer could not be read: {e})"));
            buf.clear();
            warn!(
                count,
                %status,
                %body,
                "InfluxDB refused a batch of {count} points with HTTP {status}: {body}. Those points are dropped, as sending them again would be refused again; check the [influx] url, org, bucket and token"
            );
            return;
        }
        Ok(resp) => format!("it answered HTTP {}", resp.status()),
        Err(e) => e.to_string(),
    };

    outage.dropped += trim_oldest(buf, keep);
    if !outage.failing {
        outage.failing = true;
        warn!(
            count,
            error = %why,
            "Could not send {count} points to InfluxDB: {why}. They are kept, with up to {keep} in all, and sent again at every flush until InfluxDB takes them; the oldest are dropped past that. A line follows when it does"
        );
    } else {
        debug!(count, error = %why, "InfluxDB still not taking points; kept for the next flush");
    }
}

/// Minimal URL-encoder for org / bucket query parameters. Influx names
/// are usually ASCII-safe but we encode anything non-alphanumeric to be
/// defensive.
fn urlencode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.bytes() {
        match c {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(c as char)
            }
            _ => {
                let _ = std::fmt::Write::write_fmt(&mut out, format_args!("%{c:02X}"));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dropped_points_are_reported_once_each_way() {
        let mut dropped = 0;
        assert!(!note_send(&mut dropped, true));
        assert!(note_send(&mut dropped, false), "the first drop is said");
        for _ in 0..1000 {
            assert!(!note_send(&mut dropped, false), "the rest are counted");
        }
        assert_eq!(dropped, 1001);
        assert!(note_send(&mut dropped, true), "catching up is said");
        assert_eq!(dropped, 0);
        assert!(!note_send(&mut dropped, true));
    }

    /// One request to a stand-in InfluxDB: its body, answered with `status`.
    async fn take_one(listener: &tokio::net::TcpListener, status: &str) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (mut sock, _) = listener.accept().await.unwrap();
        let mut got = Vec::new();
        let mut chunk = [0u8; 4096];
        let body = loop {
            let n = sock.read(&mut chunk).await.unwrap();
            assert!(n > 0, "the request ended early");
            got.extend_from_slice(&chunk[..n]);
            let text = String::from_utf8_lossy(&got).into_owned();
            let Some((head, body)) = text.split_once("\r\n\r\n") else {
                continue;
            };
            let len: usize = head
                .lines()
                .find_map(|l| {
                    let (k, v) = l.split_once(':')?;
                    k.eq_ignore_ascii_case("content-length")
                        .then(|| v.trim().parse().unwrap())
                })
                .unwrap();
            if body.len() >= len {
                break body.to_string();
            }
        };
        let answer = format!("HTTP/1.1 {status}\r\ncontent-length: 0\r\nconnection: close\r\n\r\n");
        sock.write_all(answer.as_bytes()).await.unwrap();
        body
    }

    fn config_for(url: String, batch: usize, capacity: usize) -> InfluxConfig {
        InfluxConfig {
            enabled: true,
            url,
            token: "t".into(),
            org: "o".into(),
            bucket: "b".into(),
            flush_interval_secs: 1,
            batch_size: batch,
            channel_capacity: capacity,
            include_devices: vec![],
            exclude_attributes: vec![],
            export_bools: true,
        }
    }

    /// A batch InfluxDB could not take was dropped: while it restarted, every
    /// point was lost. It is kept and sent again; one InfluxDB refuses as
    /// wrong is not, as it would be refused for ever.
    #[tokio::test]
    async fn a_batch_influx_could_not_take_is_sent_again() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (tx, rx) = mpsc::channel(10);
        let writer = tokio::spawn(writer_loop(config_for(url, 2, 10), rx));

        tx.send("a value=1".to_string()).await.unwrap();
        tx.send("b value=2".to_string()).await.unwrap();
        assert_eq!(
            take_one(&listener, "503 Service Unavailable").await,
            "a value=1\nb value=2"
        );
        // Sent again at the next flush.
        assert_eq!(
            take_one(&listener, "204 No Content").await,
            "a value=1\nb value=2"
        );
        // Refused as wrong: not sent again.
        tx.send("d value=4".to_string()).await.unwrap();
        tx.send("e value=5".to_string()).await.unwrap();
        assert_eq!(
            take_one(&listener, "400 Bad Request").await,
            "d value=4\ne value=5"
        );
        tx.send("f value=6".to_string()).await.unwrap();
        drop(tx);
        assert_eq!(take_one(&listener, "204 No Content").await, "f value=6");
        writer.await.unwrap();
    }

    #[test]
    fn only_the_newest_points_are_kept_while_influx_is_away() {
        let mut buf: Vec<String> = (0..5).map(|i| i.to_string()).collect();
        assert_eq!(trim_oldest(&mut buf, 3), 2);
        assert_eq!(buf, ["2", "3", "4"]);
        assert_eq!(trim_oldest(&mut buf, 3), 0);
        assert!(worth_retrying(reqwest::StatusCode::SERVICE_UNAVAILABLE));
        assert!(worth_retrying(reqwest::StatusCode::TOO_MANY_REQUESTS));
        assert!(!worth_retrying(reqwest::StatusCode::UNAUTHORIZED));
        assert!(!worth_retrying(reqwest::StatusCode::BAD_REQUEST));
    }

    #[test]
    fn urlencode_basic() {
        assert_eq!(urlencode("homecore"), "homecore");
        assert_eq!(urlencode("home core"), "home%20core");
        assert_eq!(urlencode("a/b"), "a%2Fb");
    }

    #[test]
    fn validate_rejects_missing_when_enabled() {
        let cfg = InfluxConfig {
            enabled: true,
            url: "".into(),
            token: "x".into(),
            org: "x".into(),
            bucket: "x".into(),
            flush_interval_secs: 10,
            batch_size: 100,
            channel_capacity: 100,
            include_devices: vec![],
            exclude_attributes: vec![],
            export_bools: true,
        };
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn validate_skips_when_disabled() {
        let cfg = InfluxConfig {
            enabled: false,
            url: "".into(),
            token: "".into(),
            org: "".into(),
            bucket: "".into(),
            flush_interval_secs: 10,
            batch_size: 100,
            channel_capacity: 100,
            include_devices: vec![],
            exclude_attributes: vec![],
            export_bools: true,
        };
        assert!(cfg.validate().is_ok());
    }
}
