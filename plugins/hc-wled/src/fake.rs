//! A WLED for the tests, on a local port: it answers each path with what it
//! was given (`answer`), 404 otherwise, and keeps every request it took.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

/// One request as it came: method, path (with its query) and body.
#[derive(Debug, Clone)]
pub struct Request {
    pub method: String,
    pub path: String,
    pub body: Vec<u8>,
}

impl Request {
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
}

#[derive(Default)]
struct State {
    answers: HashMap<(String, String), (u16, String)>,
    /// What the next requests to a path meet before its answer: `None`
    /// closes the connection unanswered, `Some(status)` answers that.
    trouble: HashMap<(String, String), std::collections::VecDeque<Option<u16>>>,
    got: Vec<Request>,
}

#[derive(Clone)]
pub struct FakeWled {
    /// `127.0.0.1:<port>`, as a controller's `host`.
    pub host: String,
    state: Arc<Mutex<State>>,
}

impl FakeWled {
    pub async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let host = listener.local_addr().unwrap().to_string();
        let state = Arc::new(Mutex::new(State::default()));
        let st = state.clone();
        tokio::spawn(async move {
            while let Ok((sock, _)) = listener.accept().await {
                tokio::spawn(serve(sock, st.clone()));
            }
        });
        Self { host, state }
    }

    /// Answer `method path` with `status` and `body` from now on.
    pub fn answer(&self, method: &str, path: &str, status: u16, body: &str) {
        self.state.lock().unwrap().answers.insert(
            (method.to_string(), path.to_string()),
            (status, body.to_string()),
        );
    }

    /// The next `n` requests to `method path` are read and then dropped
    /// unanswered, as a controller on weak Wi-Fi does ("connection closed
    /// before message completed"). They are still counted in [`Self::got`].
    pub fn drop_next(&self, method: &str, path: &str, n: usize) {
        self.trouble_next(method, path, n, None);
    }

    /// The next `n` requests to `method path` are answered `status`, with
    /// WLED's busy body.
    pub fn fail_next(&self, method: &str, path: &str, n: usize, status: u16) {
        self.trouble_next(method, path, n, Some(status));
    }

    fn trouble_next(&self, method: &str, path: &str, n: usize, what: Option<u16>) {
        let mut s = self.state.lock().unwrap();
        let q = s
            .trouble
            .entry((method.to_string(), path.to_string()))
            .or_default();
        q.extend(std::iter::repeat_n(what, n));
    }

    /// Every request taken, in order.
    pub fn got(&self) -> Vec<Request> {
        self.state.lock().unwrap().got.clone()
    }

    /// The requests taken for `method path`.
    pub fn got_at(&self, method: &str, path: &str) -> Vec<Request> {
        self.got()
            .into_iter()
            .filter(|r| r.method == method && r.path == path)
            .collect()
    }
}

/// One request per connection, answered and closed.
async fn serve(mut sock: TcpStream, st: Arc<Mutex<State>>) {
    let mut buf = Vec::new();
    let head_end = loop {
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break i + 4;
        }
        let mut chunk = [0u8; 4096];
        match sock.read(&mut chunk).await {
            Ok(0) | Err(_) => return,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
        }
    };
    let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
    let mut first = head.lines().next().unwrap_or_default().split(' ');
    let method = first.next().unwrap_or_default().to_string();
    let path = first.next().unwrap_or_default().to_string();
    let len = head
        .lines()
        .find_map(|l| {
            let (k, v) = l.split_once(':')?;
            k.eq_ignore_ascii_case("content-length")
                .then(|| v.trim().parse::<usize>().ok())?
        })
        .unwrap_or(0);
    while buf.len() < head_end + len {
        let mut chunk = [0u8; 4096];
        match sock.read(&mut chunk).await {
            Ok(0) | Err(_) => return,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
        }
    }
    let body = buf[head_end..head_end + len].to_vec();
    let (status, text) = {
        let mut s = st.lock().unwrap();
        s.got.push(Request {
            method: method.clone(),
            path: path.clone(),
            body,
        });
        let key = (method, path);
        match s.trouble.get_mut(&key).and_then(|q| q.pop_front()) {
            // Read, then closed without a word.
            Some(None) => return,
            Some(Some(status)) => (status, "{\"error\":3}".to_string()),
            None => s
                .answers
                .get(&key)
                .cloned()
                .unwrap_or((404, "{\"error\":\"not here\"}".into())),
        }
    };
    let reply = format!(
        "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{text}",
        text.len()
    );
    let _ = sock.write_all(reply.as_bytes()).await;
}
