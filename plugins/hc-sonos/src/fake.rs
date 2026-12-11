//! A stand-in speaker for tests: a description document and a SOAP endpoint
//! on a local port, answering each action from a closure and keeping what it
//! was sent. Never a real speaker, never the network beyond loopback.

use std::sync::{Arc, Mutex};

use sonor::Speaker;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// `(action, SOAP body)` for every request the fake answered.
pub type Log = Arc<Mutex<Vec<(String, String)>>>;

const SERVICES: &[(&str, &str)] = &[
    ("schemas-upnp-org", "AVTransport"),
    ("schemas-upnp-org", "RenderingControl"),
    ("schemas-upnp-org", "GroupRenderingControl"),
    ("schemas-upnp-org", "ZoneGroupTopology"),
    ("schemas-upnp-org", "ContentDirectory"),
    ("schemas-upnp-org", "AlarmClock"),
    ("schemas-upnp-org", "DeviceProperties"),
    ("schemas-sonos-com", "Queue"),
];

fn description(uuid: &str) -> String {
    let services: String = SERVICES
        .iter()
        .map(|(domain, name)| {
            format!(
                "<service><serviceType>urn:{domain}:service:{name}:1</serviceType>\
                 <serviceId>urn:upnp-org:serviceId:{name}</serviceId>\
                 <SCPDURL>/xml/{name}1.xml</SCPDURL>\
                 <controlURL>/{name}/Control</controlURL>\
                 <eventSubURL>/{name}/Event</eventSubURL></service>"
            )
        })
        .collect();
    format!(
        "<?xml version=\"1.0\"?><root xmlns=\"urn:schemas-upnp-org:device-1-0\">\
         <specVersion><major>1</major><minor>0</minor></specVersion><device>\
         <deviceType>urn:schemas-upnp-org:device:ZonePlayer:1</deviceType>\
         <friendlyName>Fake</friendlyName><manufacturer>Sonos, Inc.</manufacturer>\
         <modelName>Sonos One</modelName><UDN>uuid:{uuid}</UDN>\
         <serviceList>{services}</serviceList></device></root>"
    )
}

/// A speaker at a local port. `answer(action, body)` gives the inner XML of
/// the action's response, or `None` for a UPnP fault.
pub async fn speaker<F>(uuid: &str, answer: F) -> (Speaker, Log)
where
    F: Fn(&str, &str) -> Option<String> + Send + Sync + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let log: Log = Arc::default();
    let answer = Arc::new(answer);
    let desc = description(uuid);
    let task_log = log.clone();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let (log, answer, desc) = (task_log.clone(), answer.clone(), desc.clone());
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                let (head, body) = loop {
                    let Ok(n) = sock.read(&mut chunk).await else {
                        return;
                    };
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                    let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") else {
                        continue;
                    };
                    let head = String::from_utf8_lossy(&buf[..end]).to_string();
                    let len: usize = head
                        .lines()
                        .find_map(|l| {
                            let (k, v) = l.split_once(':')?;
                            k.trim()
                                .eq_ignore_ascii_case("content-length")
                                .then(|| v.trim().parse().ok())?
                        })
                        .unwrap_or(0);
                    while buf.len() < end + 4 + len {
                        let Ok(n) = sock.read(&mut chunk).await else {
                            return;
                        };
                        if n == 0 {
                            break;
                        }
                        buf.extend_from_slice(&chunk[..n]);
                    }
                    let body = String::from_utf8_lossy(&buf[end + 4..]).to_string();
                    break (head, body);
                };
                let (status, out) = if head.starts_with("GET") {
                    ("200 OK", desc)
                } else {
                    let soap = head
                        .lines()
                        .find_map(|l| {
                            let (k, v) = l.split_once(':')?;
                            k.trim()
                                .eq_ignore_ascii_case("soapaction")
                                .then(|| v.trim())
                        })
                        .unwrap_or_default()
                        .trim_matches('"')
                        .to_string();
                    let (service, action) = soap.split_once('#').unwrap_or(("", ""));
                    log.lock().unwrap().push((action.to_string(), body.clone()));
                    match answer(action, &body) {
                        Some(inner) => (
                            "200 OK",
                            format!(
                                "<s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\">\
                                 <s:Body><u:{action}Response xmlns:u=\"{service}\">{inner}\
                                 </u:{action}Response></s:Body></s:Envelope>"
                            ),
                        ),
                        None => (
                            "500 Internal Server Error",
                            "<s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\">\
                             <s:Body><s:Fault><faultcode>s:Client</faultcode>\
                             <faultstring>UPnPError</faultstring><detail>\
                             <UPnPError xmlns=\"urn:schemas-upnp-org:control-1-0\">\
                             <errorCode>402</errorCode></UPnPError></detail></s:Fault>\
                             </s:Body></s:Envelope>"
                                .to_string(),
                        ),
                    }
                };
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: text/xml\r\nContent-Length: {}\r\n\
                     Connection: close\r\n\r\n{out}",
                    out.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
                let _ = sock.flush().await;
            });
        }
    });
    let url = format!("http://{addr}/xml/device_description.xml")
        .parse()
        .unwrap();
    let device = sonor::rupnp::Device::from_url(url).await.unwrap();
    (Speaker::from_device(device).expect("a ZonePlayer"), log)
}

/// What a speaker standing still answers to a poll; anything else is a
/// fault.
pub fn quiet(action: &str) -> Option<String> {
    Some(
        match action {
            "GetTransportInfo" => "<CurrentTransportState>STOPPED</CurrentTransportState>",
            "GetTransportSettings" => "<PlayMode>NORMAL</PlayMode>",
            "GetVolume" => "<CurrentVolume>20</CurrentVolume>",
            "GetMute" => "<CurrentMute>0</CurrentMute>",
            "GetBass" => "<CurrentBass>0</CurrentBass>",
            "GetTreble" => "<CurrentTreble>0</CurrentTreble>",
            "GetLoudness" => "<CurrentLoudness>0</CurrentLoudness>",
            "GetCrossfadeMode" => "<CrossfadeMode>0</CrossfadeMode>",
            "GetPositionInfo" | "GetMediaInfo" | "GetRemainingSleepTimerDuration" => "",
            _ => return None,
        }
        .to_string(),
    )
}

/// The actions the fake was asked, in order.
pub fn actions(log: &Log) -> Vec<String> {
    log.lock().unwrap().iter().map(|(a, _)| a.clone()).collect()
}

/// The body of the first request for `action`.
pub fn body_of(log: &Log, action: &str) -> Option<String> {
    log.lock()
        .unwrap()
        .iter()
        .find(|(a, _)| a == action)
        .map(|(_, b)| b.clone())
}
