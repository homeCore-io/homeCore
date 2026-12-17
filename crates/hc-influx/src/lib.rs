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

    let mut buf: Vec<String> = Vec::with_capacity(config.batch_size);
    let mut flush = interval(Duration::from_secs(config.flush_interval_secs));
    flush.set_missed_tick_behavior(MissedTickBehavior::Skip);

    loop {
        tokio::select! {
            line = rx.recv() => {
                match line {
                    Some(l) => {
                        buf.push(l);
                        if buf.len() >= config.batch_size {
                            send_batch(&client, &endpoint, &config.token, &mut buf).await;
                        }
                    }
                    None => {
                        // Channel closed — final flush + exit.
                        if !buf.is_empty() {
                            send_batch(&client, &endpoint, &config.token, &mut buf).await;
                        }
                        return;
                    }
                }
            }
            _ = flush.tick() => {
                if !buf.is_empty() {
                    send_batch(&client, &endpoint, &config.token, &mut buf).await;
                }
            }
        }
    }
}

async fn send_batch(client: &reqwest::Client, endpoint: &str, token: &str, buf: &mut Vec<String>) {
    let body = buf.join("\n");
    let count = buf.len();
    buf.clear();

    let result = client
        .post(endpoint)
        .header("Authorization", format!("Token {token}"))
        .header("Content-Type", "text/plain; charset=utf-8")
        .body(body)
        .send()
        .await;

    match result {
        Ok(resp) if resp.status().is_success() => {
            debug!(count, "hc-influx flushed batch");
        }
        Ok(resp) => {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            warn!(
                count,
                %status,
                %body,
                "InfluxDB refused a batch of {count} points with HTTP {status}: {body}. Those points are dropped; check the [influx] url, org, bucket and token"
            );
        }
        Err(e) => {
            warn!(
                count,
                error = %e,
                "Could not send a batch of {count} points to InfluxDB: {e}. Those points are dropped; the next batch is tried as usual"
            );
        }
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
