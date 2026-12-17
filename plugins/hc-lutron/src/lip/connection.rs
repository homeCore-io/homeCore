//! TCP connection to the Lutron RA2 Main Repeater.
//!
//! The RA2 speaks a line-oriented telnet-style protocol on port 23.
//! After login the controller emits `GNET> ` as a ready prompt.  All
//! unsolicited event lines start with `~`.
//!
//! Reading strategy: bytes are read one-at-a-time and accumulated until
//! the buffer ends with `\n` OR `"GNET> "`.  This handles both event
//! lines (which end with CRLF) and the ready prompt (which may not).

use anyhow::{bail, Context, Result};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

use super::protocol::{monitoring_commands, LipMessage, QUERY_TIME};

// ---------------------------------------------------------------------------
// Reader
// ---------------------------------------------------------------------------

/// The longest line kept. Real LIP lines are well under 100 bytes.
pub const MAX_LINE: usize = 1024;

pub struct LipReader {
    read_half: tokio::net::tcp::OwnedReadHalf,
    buf: Vec<u8>,
    /// Inside an overlong line: discarding up to its end.
    skipping: bool,
}

impl LipReader {
    /// Read the next logical line from the controller, returning a parsed `LipMessage`.
    ///
    /// Accumulates bytes until:
    /// - buffer ends with `\n`  (event lines, login prompts)
    /// - buffer ends with `> ` AND starts with `G` (GNET> prompt)
    ///
    /// Cancel-safe: the bridge loop selects on this against timers, so a read
    /// dropped mid-line keeps what it had in `buf` and the next call carries
    /// on from there rather than losing the start of the line.
    pub async fn read_message(&mut self) -> Result<LipMessage> {
        loop {
            let mut byte = [0u8; 1];
            let n = self
                .read_half
                .read(&mut byte)
                .await
                .context("LIP socket read")?;
            if n == 0 {
                bail!("LIP connection closed by remote host");
            }
            self.buf.push(byte[0]);

            let s = match std::str::from_utf8(&self.buf) {
                Ok(s) => std::borrow::Cow::Borrowed(s),
                // Incomplete UTF-8 sequence at the end: keep reading.
                Err(e) if e.error_len().is_none() => continue,
                // A byte that can never become UTF-8 (a telnet IAC, line
                // noise). Waiting for the buffer to turn valid would swallow
                // every line after it until the session timed out.
                Err(_) => String::from_utf8_lossy(&self.buf),
            };
            if self.buf.len() > MAX_LINE {
                // Nothing a repeater sends is this long without a line end:
                // drop it, and the rest of it up to its end, rather than grow
                // without bound.
                if !self.skipping {
                    warn!(
                        max = MAX_LINE,
                        "The Main Repeater sent a line longer than {MAX_LINE} bytes without ending it, so it was dropped unread; reading carries on with the next line"
                    );
                }
                self.buf.clear();
                self.skipping = true;
                continue;
            }

            // Terminate on:
            //   \n          — event lines (~OUTPUT,...) and some prompts
            //   "> "        — GNET> ready prompt (and any other "> " prompt)
            //   ": "        — login: and password: prompts (no trailing newline)
            let done = s.ends_with('\n') || s.ends_with("> ") || s.ends_with(": ");

            if done {
                let line = s.trim_end_matches(['\r', '\n', ' ']).trim().to_string();
                self.buf.clear();
                if std::mem::take(&mut self.skipping) {
                    // The tail of the dropped line.
                    continue;
                }
                if !line.is_empty() {
                    debug!(raw = %line, "LIP recv");
                }
                return Ok(LipMessage::parse(&line));
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Writer task
// ---------------------------------------------------------------------------

/// Spawn a write task that owns the write half of the TCP stream.
/// All outgoing commands are sent through the returned channel.
/// If the write half closes (connection drop), subsequent sends return Err.
pub fn spawn_writer(mut write_half: tokio::net::tcp::OwnedWriteHalf) -> mpsc::Sender<String> {
    let (tx, mut rx) = mpsc::channel::<String>(64);
    tokio::spawn(async move {
        while let Some(line) = rx.recv().await {
            debug!(cmd = %line.trim_end(), "LIP send");
            if let Err(e) = write_half.write_all(line.as_bytes()).await {
                warn!(
                    error = %e,
                    cmd = %line.trim_end(),
                    "Could not write to the Main Repeater: {e}. Nothing more can be sent on this connection; the session ends and reconnects when the next send or the keepalive check fails"
                );
                break;
            }
        }
    });
    tx
}

// ---------------------------------------------------------------------------
// Connect + login
// ---------------------------------------------------------------------------

/// Connect to the RA2 repeater, authenticate, send MONITORING subscriptions,
/// and return the reader + write channel.
pub async fn connect(
    host: &str,
    port: u16,
    username: &str,
    password: &str,
) -> Result<(LipReader, mpsc::Sender<String>)> {
    info!(
        host,
        port, "Connecting to the RadioRA 2 Main Repeater at {host}:{port} and logging in"
    );
    // A host that drops packets would otherwise hold the connect for the
    // kernel's SYN retries, about two minutes.
    let stream = tokio::time::timeout(Duration::from_secs(10), TcpStream::connect((host, port)))
        .await
        .map_err(|_| anyhow::anyhow!("TCP connect to {host}:{port} timed out"))?
        .with_context(|| format!("TCP connect to {host}:{port} failed"))?;

    let (read_half, write_half) = stream.into_split();
    let mut reader = LipReader {
        read_half,
        buf: Vec::with_capacity(256),
        skipping: false,
    };
    let write_tx = spawn_writer(write_half);

    login(&mut reader, &write_tx, username, password).await?;
    send_monitoring(&write_tx).await?;

    info!(
        host,
        port,
        "Connected and logged in to the Main Repeater at {host}:{port}; event monitoring is switched on"
    );
    Ok((reader, write_tx))
}

async fn login(
    reader: &mut LipReader,
    write_tx: &mpsc::Sender<String>,
    username: &str,
    password: &str,
) -> Result<()> {
    // Wait for "login: "
    wait_for_keyword(reader, "login")
        .await
        .context("Timed out waiting for login prompt")?;
    send_cmd(write_tx, username).await?;

    // Wait for "password: "
    wait_for_keyword(reader, "password")
        .await
        .context("Timed out waiting for password prompt")?;
    send_cmd(write_tx, password).await?;

    // Wait for first GNET> prompt
    wait_for_prompt(reader)
        .await
        .context("Timed out waiting for GNET> after login")?;

    debug!(
        username,
        "The Main Repeater accepted the integration login as {username}"
    );
    Ok(())
}

async fn send_monitoring(write_tx: &mpsc::Sender<String>) -> Result<()> {
    for cmd in monitoring_commands() {
        send_line(write_tx, &cmd).await?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Send a command string terminated with `\r\n`.
pub async fn send_cmd(write_tx: &mpsc::Sender<String>, cmd: &str) -> Result<()> {
    send_line(write_tx, cmd).await
}

async fn send_line(write_tx: &mpsc::Sender<String>, line: &str) -> Result<()> {
    write_tx
        .send(format!("{line}\r\n"))
        .await
        .map_err(|_| anyhow::anyhow!("LIP write channel closed"))
}

/// Wait until a message contains `keyword` (case-insensitive) within 10 s.
async fn wait_for_keyword(reader: &mut LipReader, keyword: &str) -> Result<()> {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            match reader.read_message().await? {
                LipMessage::Unknown(s) if s.to_lowercase().contains(keyword) => return Ok(()),
                _ => {}
            }
        }
    })
    .await
    .map_err(|_| anyhow::anyhow!("timeout waiting for '{keyword}'"))?
}

/// Wait until a `GNET>` prompt arrives within 10 s.
async fn wait_for_prompt(reader: &mut LipReader) -> Result<()> {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if matches!(reader.read_message().await?, LipMessage::Prompt) {
                return Ok::<(), anyhow::Error>(());
            }
        }
    })
    .await
    .map_err(|_| anyhow::anyhow!("timeout waiting for GNET>"))?
}

/// Send a keepalive: ask the repeater the time ([`QUERY_TIME`]).
///
/// This used to be a bare CR/LF, answered only by the `GNET>` prompt — which
/// the session turns off at login (`#MONITORING,12,2`), so a quiet house
/// could leave the keepalive unanswered and the session dropped every minute
/// or so. A query is answered whatever the prompt setting, with a
/// `~SYSTEM,1,…` line the reader parses as [`LipMessage::System`].
pub async fn send_keepalive(write_tx: &mpsc::Sender<String>) -> Result<()> {
    send_line(write_tx, QUERY_TIME).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    /// A reader fed `bytes` by a local socket standing in for the repeater.
    async fn reader_fed(bytes: &'static [u8]) -> LipReader {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            s.write_all(bytes).await.unwrap();
            // Hold the socket open: a close would end the read either way.
            tokio::time::sleep(Duration::from_secs(5)).await;
        });
        let (read_half, _write) = TcpStream::connect(addr).await.unwrap().into_split();
        std::mem::forget(_write);
        LipReader {
            read_half,
            buf: Vec::new(),
            skipping: false,
        }
    }

    async fn next(reader: &mut LipReader) -> LipMessage {
        tokio::time::timeout(Duration::from_secs(2), reader.read_message())
            .await
            .expect("a line, not a wait")
            .unwrap()
    }

    /// **The keepalive nobody answered.** With the prompt off
    /// (`#MONITORING,12,2`), a bare CR/LF may draw nothing from a real
    /// repeater, so a quiet house dropped its session every minute or so.
    /// The keepalive is a question now, and its answer a line of its own.
    #[tokio::test]
    async fn the_keepalive_is_a_question_the_repeater_answers() {
        let (tx, mut rx) = mpsc::channel(1);
        send_keepalive(&tx).await.unwrap();
        assert_eq!(rx.recv().await.unwrap(), "?SYSTEM,1\r\n");
        let mut r = reader_fed(b"~SYSTEM,1,21:04:59\r\n").await;
        assert!(matches!(
            next(&mut r).await,
            LipMessage::System { action: 1, .. }
        ));
    }

    #[tokio::test]
    async fn a_byte_that_is_not_utf8_does_not_swallow_the_lines_after_it() {
        // Telnet option negotiation (IAC WILL ECHO) ahead of the login prompt.
        let mut r = reader_fed(b"\xff\xfb\x01login: ").await;
        match next(&mut r).await {
            LipMessage::Unknown(s) => assert!(s.contains("login"), "{s:?}"),
            other => panic!("expected the login prompt, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn an_overlong_line_is_dropped_and_the_next_one_read() {
        static BYTES: std::sync::OnceLock<Vec<u8>> = std::sync::OnceLock::new();
        let bytes = BYTES.get_or_init(|| {
            let mut b = vec![b'x'; MAX_LINE + 10];
            b.extend_from_slice(b"\r\nGNET> ");
            b
        });
        let mut r = reader_fed(bytes).await;
        assert!(matches!(next(&mut r).await, LipMessage::Prompt));
    }
}
