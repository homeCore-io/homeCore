//! A `tracing_subscriber::Layer` implementation that ships log events to a
//! remote syslog server over UDP or TCP without any external syslog crate.
//!
//! Protocols supported:
//!   - RFC 3164 (BSD syslog): `<PRI>TIMESTAMP HOSTNAME APP[PID]: MESSAGE`
//!   - RFC 5424 (IETF syslog): `<PRI>1 TIMESTAMP HOSTNAME APP PID - - MESSAGE`
//!
//! TCP framing follows RFC 6587 octet-counting: `{len} {message}\n`.

use std::io::Write;
use std::net::{TcpStream, ToSocketAddrs, UdpSocket};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use tracing::{Event, Level, Subscriber};
use tracing_subscriber::layer::Context;
use tracing_subscriber::registry::LookupSpan;
use tracing_subscriber::Layer;

use hc_types::log_line::{is_secret_name, redact_text, REDACTED};

use crate::config::{facility_code, SyslogConfig, SyslogProtocol, SyslogTransport};

// ── transport ──────────────────────────────────────────────────────────────

/// How long one write, or one connect, may hold up the thread that logged.
const TCP_TIMEOUT: Duration = Duration::from_secs(1);
/// How long to leave a syslog server that failed before trying it again.
const TCP_RETRY: Duration = Duration::from_secs(30);

enum Transport {
    Udp(UdpSocket),
    Tcp(Mutex<TcpSink>),
}

/// A TCP connection to the syslog server that is never waited on for long:
/// a server that is down or stops reading costs one bounded wait, then is
/// left alone for [`TCP_RETRY`] and reconnected. Logging must never stall
/// on syslog.
struct TcpSink {
    addr: String,
    stream: Option<TcpStream>,
    retry_at: Instant,
    retry: Duration,
}

impl TcpSink {
    fn new(addr: String) -> Self {
        let mut sink = Self {
            addr,
            stream: None,
            retry_at: Instant::now(),
            retry: TCP_RETRY,
        };
        sink.connect();
        sink
    }

    fn connect(&mut self) {
        let stream = self
            .addr
            .to_socket_addrs()
            .ok()
            .and_then(|mut a| a.next())
            .and_then(|a| TcpStream::connect_timeout(&a, TCP_TIMEOUT).ok())
            .filter(|s| s.set_write_timeout(Some(TCP_TIMEOUT)).is_ok());
        if stream.is_none() {
            self.retry_at = Instant::now() + self.retry;
        }
        self.stream = stream;
    }

    fn send(&mut self, framed: &[u8]) {
        if self.stream.is_none() && Instant::now() >= self.retry_at {
            self.connect();
        }
        let Some(stream) = self.stream.as_mut() else {
            return;
        };
        if stream.write_all(framed).is_err() {
            // Closed, or stopped reading. A timed-out write may have left
            // half a frame, so this connection can't be used again.
            self.stream = None;
            self.retry_at = Instant::now() + self.retry;
        }
    }
}

impl Transport {
    fn send(&self, msg: &str) {
        match self {
            Transport::Udp(sock) => {
                let _ = sock.send(msg.as_bytes());
            }
            Transport::Tcp(mutex) => {
                if let Ok(mut sink) = mutex.lock() {
                    // RFC 6587 §3.4.1 octet-counting framing
                    let framed = format!("{} {}\n", msg.len(), msg);
                    sink.send(framed.as_bytes());
                }
            }
        }
    }
}

// ── layer ──────────────────────────────────────────────────────────────────

pub struct SyslogLayer {
    transport: Transport,
    facility: u8,
    app_name: String,
    protocol: SyslogProtocol,
    hostname: String,
    pid: u32,
    use_local_time: bool,
}

impl SyslogLayer {
    /// `use_local_time`: when `true`, timestamps use the local system timezone;
    /// when `false`, timestamps are UTC (the former default behaviour).
    pub fn new(config: &SyslogConfig, use_local_time: bool) -> anyhow::Result<Self> {
        let addr = format!("{}:{}", config.host, config.port);
        let transport = match config.transport {
            SyslogTransport::Udp => {
                let sock = UdpSocket::bind("0.0.0.0:0")?;
                sock.connect(&addr)?;
                Transport::Udp(sock)
            }
            SyslogTransport::Tcp => {
                // A server that is down now is tried again later, not
                // given up on for the life of the process.
                let sink = TcpSink::new(addr);
                if sink.stream.is_none() {
                    eprintln!(
                        "hc-logging: syslog server {} not reachable; will retry",
                        sink.addr
                    );
                }
                Transport::Tcp(Mutex::new(sink))
            }
        };

        Ok(Self {
            transport,
            facility: facility_code(&config.facility),
            app_name: config.app_name.clone(),
            protocol: config.protocol.clone(),
            hostname: read_hostname(),
            pid: std::process::id(),
            use_local_time,
        })
    }

    fn severity(level: &Level) -> u8 {
        match *level {
            Level::ERROR => 3, // ERR
            Level::WARN => 4,  // WARNING
            Level::INFO => 6,  // INFO
            Level::DEBUG => 7, // DEBUG
            Level::TRACE => 7, // DEBUG (syslog has no TRACE)
        }
    }

    fn pri(&self, level: &Level) -> u8 {
        self.facility * 8 + Self::severity(level)
    }

    fn format_rfc3164(&self, level: &Level, target: &str, message: &str) -> String {
        let pri = self.pri(level);
        // RFC 3164 timestamp has no timezone indicator; use local or UTC per config.
        let ts = if self.use_local_time {
            hc_time::now_local().format("%b %e %H:%M:%S").to_string()
        } else {
            chrono::Utc::now().format("%b %e %H:%M:%S").to_string()
        };
        format!(
            "<{pri}>{ts} {host} {app}[{pid}]: [{target}] {message}",
            host = self.hostname,
            app = self.app_name,
            pid = self.pid,
        )
    }

    fn format_rfc5424(&self, level: &Level, target: &str, message: &str) -> String {
        let pri = self.pri(level);
        // RFC 5424 uses RFC 3339; include offset for local, Z for UTC.
        let ts = if self.use_local_time {
            hc_time::now_local().to_rfc3339_opts(chrono::SecondsFormat::Millis, false)
        } else {
            chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
        };
        // Version=1, structured-data="-", msgid="-"
        format!(
            "<{pri}>1 {ts} {host} {app} {pid} - - [{target}] {message}",
            host = self.hostname,
            app = self.app_name,
            pid = self.pid,
        )
    }
}

impl<S> Layer<S> for SyslogLayer
where
    S: Subscriber + for<'a> LookupSpan<'a>,
{
    fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
        let meta = event.metadata();
        let level = meta.level();
        let target = meta.target();

        let mut visitor = FieldVisitor::default();
        event.record(&mut visitor);
        let message = visitor.message();

        let formatted = match self.protocol {
            SyslogProtocol::Rfc3164 => self.format_rfc3164(level, target, &message),
            SyslogProtocol::Rfc5424 => self.format_rfc5424(level, target, &message),
        };

        self.transport.send(&formatted);
    }
}

// ── field visitor ──────────────────────────────────────────────────────────

#[derive(Default)]
struct FieldVisitor {
    message: String,
    extras: Vec<String>,
}

impl tracing::field::Visit for FieldVisitor {
    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        if field.name() == "message" {
            self.message = value.to_string();
        } else {
            self.extra(field, value.to_string());
        }
    }

    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            // strip surrounding quotes that Debug adds to strings
            let s = format!("{:?}", value);
            self.message = s.trim_matches('"').to_string();
        } else {
            self.extra(field, format!("{:?}", value));
        }
    }

    fn record_i64(&mut self, field: &tracing::field::Field, value: i64) {
        self.extra(field, value.to_string());
    }

    fn record_u64(&mut self, field: &tracing::field::Field, value: u64) {
        self.extra(field, value.to_string());
    }

    fn record_bool(&mut self, field: &tracing::field::Field, value: bool) {
        self.extra(field, value.to_string());
    }
}

impl FieldVisitor {
    /// `name=value`, or `name=<redacted>` for a field named like a secret —
    /// the rule `LogLine::redacted` applies to the live stream.
    fn extra(&mut self, field: &tracing::field::Field, value: String) {
        let value = if is_secret_name(field.name()) {
            REDACTED.to_string()
        } else {
            value
        };
        self.extras.push(format!("{}={}", field.name(), value));
    }

    /// The line's text, with `Bearer …` and `token=…` masked wherever they
    /// appear in the message or a value.
    fn message(&self) -> String {
        let text = if self.extras.is_empty() {
            self.message.clone()
        } else {
            format!("{} ({})", self.message, self.extras.join(", "))
        };
        redact_text(&text)
    }
}

// ── hostname ───────────────────────────────────────────────────────────────

fn read_hostname() -> String {
    // Try /etc/hostname first (Linux), then HOSTNAME env var, then fallback.
    std::fs::read_to_string("/etc/hostname")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| std::env::var("HOSTNAME").unwrap_or_else(|_| "localhost".into()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    use std::net::TcpListener;

    /// A server that accepts but stops reading fills the socket; a write
    /// must give up after a bounded wait instead of stalling every thread
    /// that logs, and later lines must not wait again.
    #[test]
    fn a_server_that_stops_reading_does_not_stall_logging() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut sink = TcpSink::new(addr);
            let _held = listener.accept().unwrap();
            let chunk = vec![b'x'; 64 * 1024];
            for _ in 0..1024 {
                sink.send(&chunk);
            }
            let _ = done_tx.send(sink.stream.is_none());
        });
        let dropped = done_rx
            .recv_timeout(Duration::from_secs(30))
            .expect("64 MB to a server that never reads must not block");
        assert!(dropped, "the stalled connection is let go");
    }

    /// What reaches the syslog server has its secrets masked, by the rule the
    /// live stream uses.
    #[test]
    fn secrets_are_masked_before_syslog() {
        use tracing_subscriber::prelude::*;
        let server = UdpSocket::bind("127.0.0.1:0").unwrap();
        server
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let cfg = SyslogConfig {
            host: "127.0.0.1".into(),
            port: server.local_addr().unwrap().port(),
            ..SyslogConfig::default()
        };
        let layer = SyslogLayer::new(&cfg, false).unwrap();
        let sub = tracing_subscriber::Registry::default().with(layer);
        tracing::subscriber::with_default(sub, crate::redact::tests::log_two_secrets);

        let mut out = String::new();
        let mut buf = [0u8; 4096];
        for _ in 0..2 {
            let n = server.recv(&mut buf).unwrap();
            out.push_str(&String::from_utf8_lossy(&buf[..n]));
            out.push('\n');
        }
        crate::redact::tests::assert_masked(&out);
        assert!(out.contains("password=<redacted>"), "{out}");
        assert!(out.contains("Bearer <redacted>"), "{out}");
    }

    /// A server that went away is reconnected once the retry time passes.
    #[test]
    fn a_lost_server_is_reconnected() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let mut sink = TcpSink::new(addr);
        sink.retry = Duration::ZERO;
        drop(listener.accept().unwrap());
        // The first writes after the close may still be buffered; it is
        // noticed within a few.
        for _ in 0..50 {
            sink.send(b"lost\n");
            if sink.stream.is_none() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(sink.stream.is_none(), "the closed connection is noticed");
        sink.send(b"5 again\n");
        let (mut conn, _) = listener.accept().unwrap();
        let mut got = [0u8; 8];
        conn.read_exact(&mut got).unwrap();
        assert_eq!(&got, b"5 again\n");
    }
}
