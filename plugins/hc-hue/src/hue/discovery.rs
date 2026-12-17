use anyhow::Result;
use reqwest::Client;
use reqwest::Url;
use serde::Deserialize;
use std::collections::HashSet;
use std::net::IpAddr;
use std::time::Duration;
use tokio::net::UdpSocket;
use tokio::time::Instant;
use tracing::{debug, info, warn};

use crate::config::HueConfig;

use super::models::DiscoveredBridge;

pub async fn discover_bridges(cfg: &HueConfig) -> Result<Vec<DiscoveredBridge>> {
    if !cfg.discovery_enabled {
        info!("Hue bridge discovery is off (discovery_enabled = false); only the bridges in the settings and on the plugin's page are used");
        return Ok(Vec::new());
    }

    let mut results: Vec<DiscoveredBridge> = Vec::new();
    let mut seen = HashSet::new();

    match discover_via_ssdp(cfg.discovery_timeout_secs).await {
        Ok(list) => merge_results(list, &mut results, &mut seen),
        Err(e) => {
            warn!(error = %e, "Could not look for Hue bridges on the local network (SSDP): {e:#}. Going on without what it would have found{}", if cfg.discovery_cloud_fallback { "; Philips' online lookup is tried next" } else { "" });
        }
    }

    // Philips' endpoint only when the network found nothing, as its setting
    // says: asked every time, it cost up to the timeout again.
    if cfg.discovery_cloud_fallback && results.is_empty() {
        match discover_via_nupnp(cfg.discovery_timeout_secs).await {
            Ok(list) => merge_results(list, &mut results, &mut seen),
            Err(e) => {
                warn!(error = %e, "Philips' online bridge lookup (discovery.meethue.com) failed: {e:#}. No bridge is found by discovery; the ones in the settings and on the plugin's page are still used");
            }
        }
    }

    info!(
        count = results.len(),
        "Hue bridge discovery finished: {} bridge(s) found",
        results.len()
    );
    Ok(results)
}

/// Merge a fresh batch of bridges into `results`, deduping by bridge_id.
///
/// SSDP returns uppercase ids; the N-UPnP cloud API returns lowercase
/// — same physical bridge. Normalize on lowercase before keying. When
/// the same id arrives twice, prefer the entry with the more-informative
/// name: SSDP exposes the user-set name ("Hue Bridge", "Living Room"),
/// while N-UPnP defaults to an autogen "hue-<6hex>" placeholder. If a
/// later batch supplies a friendlier name for an already-seen bridge,
/// upgrade in place.
fn merge_results(
    incoming: Vec<DiscoveredBridge>,
    results: &mut Vec<DiscoveredBridge>,
    seen: &mut HashSet<String>,
) {
    for bridge in incoming {
        let key = bridge.bridge_id.to_ascii_lowercase();
        if seen.insert(key.clone()) {
            results.push(bridge);
            continue;
        }
        // Already have this bridge. Upgrade the stored name if the new
        // one is more informative.
        if let Some(existing) = results
            .iter_mut()
            .find(|b| b.bridge_id.eq_ignore_ascii_case(&bridge.bridge_id))
        {
            if name_is_better(&bridge.name, &existing.name) {
                existing.name = bridge.name;
            }
        }
    }
}

fn name_is_better(candidate: &str, current: &str) -> bool {
    if candidate.trim().is_empty() {
        return false;
    }
    if current.trim().is_empty() {
        return true;
    }
    let cand_autogen = is_autogen_name(candidate);
    let curr_autogen = is_autogen_name(current);
    // Prefer non-autogen over autogen; otherwise leave the existing
    // name in place.
    curr_autogen && !cand_autogen
}

/// "hue-001788ff" is the N-UPnP autogen name for an unconfigured
/// bridge — case-insensitive `hue-` prefix followed by hex chars.
fn is_autogen_name(name: &str) -> bool {
    let trimmed = name.trim();
    let lower = trimmed.to_ascii_lowercase();
    if !lower.starts_with("hue-") {
        return false;
    }
    let suffix = &trimmed[4..];
    !suffix.is_empty() && suffix.chars().all(|c| c.is_ascii_hexdigit())
}

#[derive(Debug, Deserialize)]
struct NupnpBridge {
    id: String,
    internalipaddress: String,
}

#[derive(Debug, Deserialize)]
struct BridgeConfig {
    #[serde(default)]
    bridgeid: String,
    #[serde(default)]
    name: String,
}

async fn discover_via_nupnp(timeout_secs: u64) -> Result<Vec<DiscoveredBridge>> {
    let client = Client::builder()
        .timeout(Duration::from_secs(timeout_secs.max(1)))
        .build()?;

    let items = client
        .get("https://discovery.meethue.com")
        .send()
        .await?
        .error_for_status()?
        .json::<Vec<NupnpBridge>>()
        .await?;

    let mut bridges = Vec::new();
    for item in items {
        let short = item.id.chars().take(8).collect::<String>();
        bridges.push(DiscoveredBridge {
            name: format!("hue-{short}"),
            bridge_id: item.id,
            host: item.internalipaddress,
        });
    }

    Ok(bridges)
}

async fn discover_via_ssdp(timeout_secs: u64) -> Result<Vec<DiscoveredBridge>> {
    let socket = UdpSocket::bind("0.0.0.0:0").await?;
    let msg = concat!(
        "M-SEARCH * HTTP/1.1\r\n",
        "HOST:239.255.255.250:1900\r\n",
        "MAN:\"ssdp:discover\"\r\n",
        "MX:2\r\n",
        "ST:upnp:rootdevice\r\n",
        "\r\n"
    );
    socket
        .send_to(msg.as_bytes(), "239.255.255.250:1900")
        .await?;

    let mut hosts = HashSet::new();
    let deadline = Instant::now() + Duration::from_secs(timeout_secs.max(1));
    let mut buf = vec![0u8; 2048];

    loop {
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        let remain = deadline - now;

        match tokio::time::timeout(remain, socket.recv_from(&mut buf)).await {
            Ok(Ok((n, src))) => {
                let resp = String::from_utf8_lossy(&buf[..n]);
                match ssdp_reply_host(&resp, src.ip()) {
                    Some(host) => {
                        hosts.insert(host);
                    }
                    None => debug!(
                        %src,
                        "Ignoring an SSDP reply whose LOCATION names another address"
                    ),
                }
            }
            // One bad datagram (an ICMP unreachable surfacing, a truncated
            // packet) says nothing about the replies still to come; keep
            // listening until the deadline, without spinning on an error
            // that repeats.
            Ok(Err(e)) => {
                debug!(error = %e, "SSDP receive error; still listening");
                tokio::time::sleep(SSDP_ERROR_PAUSE.min(remain)).await;
            }
            Err(_) => break,
        }
    }

    enrich_hosts_with_bridge_config(hosts, timeout_secs).await
}

fn parse_ssdp_header(response: &str, key: &str) -> Option<String> {
    let wanted = key.to_ascii_lowercase();
    for line in response.lines() {
        let trimmed = line.trim();
        let mut parts = trimmed.splitn(2, ':');
        let Some(k) = parts.next() else { continue };
        let Some(v) = parts.next() else { continue };
        if k.trim().eq_ignore_ascii_case(&wanted) {
            return Some(v.trim().to_string());
        }
    }
    None
}

/// How long to wait after an SSDP receive error before listening again.
const SSDP_ERROR_PAUSE: Duration = Duration::from_millis(50);

/// The address to ask whether an SSDP reply came from a Hue bridge: the
/// address it came from. A LOCATION is followed only when its host is that
/// same address; one naming somewhere else is not followed, and the reply
/// is skipped (`None`), so a reply cannot send the probe to a third host.
fn ssdp_reply_host(resp: &str, src: IpAddr) -> Option<String> {
    let Some(loc) = parse_ssdp_header(resp, "location") else {
        return Some(src.to_string());
    };
    // A name, not an address, is never the address the reply came from.
    let named = Url::parse(&loc).ok().and_then(|u| {
        u.host_str()?
            .trim_start_matches('[')
            .trim_end_matches(']')
            .parse::<IpAddr>()
            .ok()
    });
    (named == Some(src)).then(|| src.to_string())
}

/// Ask every SSDP responder whether it is a Hue bridge — all of them at once.
///
/// The M-SEARCH above uses `ST:upnp:rootdevice`, so every UPnP device on the
/// network answers: TVs, printers, the router, speakers. Nearly all of them
/// then fail to serve `/api/config`, and most fail by not answering at all,
/// which costs the full timeout each.
///
/// This used to be a serial `for` loop, so startup was
/// `responders x timeout` — on a house with fifteen UPnP devices and the
/// default 5s timeout, over a minute of dead wait before the plugin could
/// register. Concurrently it is one timeout regardless of how many answer.
async fn enrich_hosts_with_bridge_config(
    hosts: HashSet<String>,
    timeout_secs: u64,
) -> Result<Vec<DiscoveredBridge>> {
    let client = Client::builder()
        .timeout(Duration::from_secs(timeout_secs.max(1)))
        .build()?;

    let probes = hosts.into_iter().map(|host| {
        let client = client.clone();
        async move { probe_host(&client, host).await }
    });

    let bridges = futures_util::future::join_all(probes)
        .await
        .into_iter()
        .flatten()
        .collect::<Vec<_>>();

    Ok(bridges)
}

/// `None` for anything that is not a Hue bridge — unreachable, wrong shape, or
/// no bridge id. Never an error: one uncooperative device on the LAN must not
/// fail discovery for the rest.
async fn probe_host(client: &Client, host: String) -> Option<DiscoveredBridge> {
    let url = format!("http://{host}/api/config");
    let resp = client
        .get(&url)
        .send()
        .await
        .ok()?
        .error_for_status()
        .ok()?;
    let cfg = resp.json::<BridgeConfig>().await.ok()?;

    if cfg.bridgeid.is_empty() {
        return None;
    }

    let name = if cfg.name.is_empty() {
        let short = cfg.bridgeid.chars().take(8).collect::<String>();
        format!("hue-{short}")
    } else {
        cfg.name
    };

    Some(DiscoveredBridge {
        name,
        bridge_id: cfg.bridgeid,
        host,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    /// Bind a socket that accepts connections and then says nothing, so every
    /// request against it burns the full client timeout. That is exactly what
    /// most SSDP responders do — a TV or a printer answers the M-SEARCH and
    /// then ignores `GET /api/config`.
    async fn silent_host() -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((sock, _)) = listener.accept().await {
                held.push(sock); // hold it open; never respond
            }
        });
        addr.to_string()
    }

    /// The regression this guards: probing was a serial loop, so startup cost
    /// `responders x timeout`. Eight silent hosts at a 1s timeout took 8s
    /// before and takes ~1s now. The threshold is deliberately loose — this is
    /// asserting concurrency, not benchmarking a machine.
    #[tokio::test]
    async fn silent_hosts_are_probed_concurrently_not_one_after_another() {
        let mut hosts = HashSet::new();
        for _ in 0..8 {
            hosts.insert(silent_host().await);
        }

        let started = Instant::now();
        let found = enrich_hosts_with_bridge_config(hosts, 1).await.unwrap();
        let elapsed = started.elapsed();

        assert!(found.is_empty(), "silent hosts are not Hue bridges");
        assert!(
            elapsed < Duration::from_secs(4),
            "8 hosts at a 1s timeout took {elapsed:?} — serial would be ~8s"
        );
    }

    #[tokio::test]
    async fn an_unreachable_host_does_not_sink_the_others() {
        // Port 1 on loopback refuses immediately; the silent one times out.
        // Neither may turn into an error for the whole discovery run.
        let mut hosts = HashSet::new();
        hosts.insert("127.0.0.1:1".to_string());
        hosts.insert(silent_host().await);

        let found = enrich_hosts_with_bridge_config(hosts, 1).await.unwrap();
        assert!(found.is_empty());
    }

    #[tokio::test]
    async fn no_hosts_is_not_an_error() {
        let found = enrich_hosts_with_bridge_config(HashSet::new(), 5)
            .await
            .unwrap();
        assert!(found.is_empty());
    }

    /// A reply is asked about at the address it came from; its LOCATION is
    /// followed only when it names that same address.
    #[test]
    fn an_ssdp_location_is_followed_only_to_its_sender() {
        let src: IpAddr = "192.168.1.20".parse().unwrap();
        let reply = |loc: &str| {
            format!("HTTP/1.1 200 OK\r\nLOCATION: {loc}\r\nST: upnp:rootdevice\r\n\r\n")
        };
        assert_eq!(
            ssdp_reply_host(&reply("http://192.168.1.20:80/description.xml"), src),
            Some("192.168.1.20".to_string())
        );
        assert_eq!(
            ssdp_reply_host(&reply("http://10.9.9.9:80/description.xml"), src),
            None
        );
        assert_eq!(
            ssdp_reply_host(&reply("http://evil.example/description.xml"), src),
            None
        );
        assert_eq!(ssdp_reply_host(&reply("not a url"), src), None);
        // No LOCATION: the sender itself.
        assert_eq!(
            ssdp_reply_host("HTTP/1.1 200 OK\r\nST: upnp:rootdevice\r\n\r\n", src),
            Some("192.168.1.20".to_string())
        );
    }
}
