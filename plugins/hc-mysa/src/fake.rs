//! A stand-in for a cloud API, in tests: answers each request with the next
//! of its answers and keeps each request's line (`GET /v1/devices?...`).

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

pub struct Fake {
    pub base: String,
    seen: Arc<Mutex<Vec<String>>>,
}

impl Fake {
    /// Every request so far, as `METHOD /path`.
    pub fn seen(&self) -> Vec<String> {
        self.seen.lock().unwrap().clone()
    }
}

/// Answers `(status, body)` in turn; past the end, `500 {}`.
pub async fn serve(answers: Vec<(u16, &str)>) -> Fake {
    let answers: Vec<(u16, String)> = answers
        .into_iter()
        .map(|(s, b)| (s, b.to_string()))
        .collect();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let seen2 = Arc::clone(&seen);
    let next = Arc::new(AtomicUsize::new(0));
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                return;
            };
            let mut buf = vec![0u8; 65536];
            let mut got = 0;
            let mut line = String::new();
            loop {
                let n = sock.read(&mut buf[got..]).await.unwrap_or(0);
                if n == 0 {
                    break;
                }
                got += n;
                let text = String::from_utf8_lossy(&buf[..got]).to_string();
                if let Some((head, body)) = text.split_once("\r\n\r\n") {
                    let len = head
                        .lines()
                        .find_map(|l| {
                            l.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .map(|v| v.trim().parse::<usize>().unwrap_or(0))
                        })
                        .unwrap_or(0);
                    if body.len() >= len {
                        line = head
                            .lines()
                            .next()
                            .unwrap_or_default()
                            .rsplit_once(' ')
                            .map(|(l, _)| l.to_string())
                            .unwrap_or_default();
                        break;
                    }
                }
            }
            seen2.lock().unwrap().push(line);
            let i = next.fetch_add(1, Ordering::SeqCst);
            let (status, body) = answers.get(i).cloned().unwrap_or((500, "{}".to_string()));
            let reply = format!(
                "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = sock.write_all(reply.as_bytes()).await;
        }
    });
    Fake { base, seen }
}
