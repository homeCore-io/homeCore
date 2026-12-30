//! HTTP client that speaks to the homeCore API over either TCP or
//! a Unix domain socket.
//!
//! The UDS path grants implicit Admin scope (see `auth.admin_uds` on the
//! server side), so same-host admin tooling needs no token. The TCP path
//! is used for remote or token-auth operations.

use anyhow::{anyhow, Context, Result};
use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::{Method, Request, StatusCode};
use hyper_util::client::legacy::Client as HyperClient;
use hyperlocal::{UnixClientExt, UnixConnector, Uri as UnixUri};
use serde::{de::DeserializeOwned, Serialize};
use std::path::{Path, PathBuf};

/// A request core answered with an error status. Kept as a type so the
/// binary can turn it into an exit code a script can branch on.
#[derive(Debug)]
pub struct ApiError {
    pub status: u16,
    pub method: String,
    pub path: String,
    pub body: String,
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Core's errors are `{"error": "..."}`; show the message alone.
        let msg = serde_json::from_str::<serde_json::Value>(&self.body)
            .ok()
            .and_then(|v| v.get("error").and_then(|e| e.as_str()).map(str::to_string))
            .unwrap_or_else(|| self.body.clone());
        write!(f, "{} {} → {}: {msg}", self.method, self.path, self.status)
    }
}

impl std::error::Error for ApiError {}

/// Core could not be reached at all: refused, timed out, no socket.
#[derive(Debug)]
pub struct Unreachable(pub String);

impl std::fmt::Display for Unreachable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "cannot reach homeCore: {}", self.0)
    }
}

impl std::error::Error for Unreachable {}

/// Transport selection — how the client talks to the server.
#[derive(Debug, Clone)]
pub enum Transport {
    Tcp {
        /// Base URL like `http://127.0.0.1:8080`. No trailing slash.
        base_url: String,
        /// Optional bearer token — applied as `Authorization: Bearer ...`.
        token: Option<String>,
    },
    Uds {
        /// Path to the admin socket, e.g. `/run/homecore/admin.sock`.
        socket: PathBuf,
    },
}

/// HTTP client for the homeCore API.
#[derive(Clone)]
pub struct Client {
    transport: Transport,
    uds_client: HyperClient<UnixConnector, Full<Bytes>>,
    tcp_client: reqwest::Client,
}

impl Client {
    pub fn new(transport: Transport) -> Self {
        let uds_client: HyperClient<UnixConnector, Full<Bytes>> = HyperClient::unix();
        let tcp_client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(30))
            .build()
            .expect("reqwest client builder should never fail with default options");
        Self {
            transport,
            uds_client,
            tcp_client,
        }
    }

    pub fn transport(&self) -> &Transport {
        &self.transport
    }

    /// Cheap reachability probe. Hits `/api/v1/health` with a short timeout.
    pub async fn probe(&self) -> Result<()> {
        let _: serde_json::Value = self.get("/health").await?;
        Ok(())
    }

    /// `GET {base}/api/v1/{path}` — `path` starts with `/`.
    pub async fn get<T: DeserializeOwned>(&self, path: &str) -> Result<T> {
        self.request(Method::GET, path, Option::<&()>::None).await
    }

    /// `POST {base}/api/v1/{path}` with a JSON body.
    pub async fn post<B: Serialize, T: DeserializeOwned>(&self, path: &str, body: &B) -> Result<T> {
        self.request(Method::POST, path, Some(body)).await
    }

    /// `DELETE {base}/api/v1/{path}` — no body, ignores response body.
    ///
    /// Only the body is ignored. A refusal (403, 404…) or a homeCore that
    /// cannot be reached is an error like any other request's: this used to
    /// answer `Ok` whatever happened, so `api-key revoke` and `user delete`
    /// said they had worked when nothing was deleted.
    pub async fn delete(&self, path: &str) -> Result<()> {
        self.send(Method::DELETE, path, Option::<&()>::None)
            .await
            .map(|_body| ())
    }

    /// `PUT {base}/api/v1/{path}` with a JSON body.
    pub async fn put<B: Serialize, T: DeserializeOwned>(&self, path: &str, body: &B) -> Result<T> {
        self.request(Method::PUT, path, Some(body)).await
    }

    /// `PATCH {base}/api/v1/{path}` with a JSON body.
    pub async fn patch<B: Serialize, T: DeserializeOwned>(
        &self,
        path: &str,
        body: &B,
    ) -> Result<T> {
        self.request(Method::PATCH, path, Some(body)).await
    }

    async fn request<B: Serialize, T: DeserializeOwned>(
        &self,
        method: Method,
        path: &str,
        body: Option<&B>,
    ) -> Result<T> {
        let bytes = self.send(method, path, body).await?;
        if bytes.is_empty() {
            // Some endpoints return 204 No Content. The generic deserialiser
            // needs *something*; try the unit-typed Null fallback.
            return serde_json::from_slice::<T>(b"null").map_err(|_| {
                anyhow!("server returned empty body; expected a value of the requested type")
            });
        }
        serde_json::from_slice(&bytes)
            .with_context(|| format!("deserialising response from /api/v1{path}"))
    }

    /// Send one request and hand back the body of a successful answer.
    /// Anything but a 2xx is an [`ApiError`]; no answer at all is
    /// [`Unreachable`].
    async fn send<B: Serialize>(
        &self,
        method: Method,
        path: &str,
        body: Option<&B>,
    ) -> Result<Vec<u8>> {
        let full_path = format!("/api/v1{path}");
        let (status, bytes) = match &self.transport {
            Transport::Tcp { base_url, token } => {
                let url = format!("{}{}", base_url.trim_end_matches('/'), full_path);
                let mut req = self.tcp_client.request(method.clone(), &url);
                if let Some(t) = token {
                    req = req.bearer_auth(t);
                }
                if let Some(b) = body {
                    req = req.json(b);
                }
                let resp = req.send().await.map_err(|e| {
                    if e.is_connect() || e.is_timeout() {
                        anyhow::Error::new(Unreachable(format!("{base_url}: {e}")))
                    } else {
                        anyhow::Error::new(e).context(format!("{method} {url}"))
                    }
                })?;
                let status = resp.status();
                let bytes = resp.bytes().await.context("reading response body")?;
                (
                    StatusCode::from_u16(status.as_u16()).unwrap(),
                    bytes.to_vec(),
                )
            }
            Transport::Uds { socket } => {
                let uri: hyper::Uri = UnixUri::new(socket.clone(), &full_path).into();
                let mut builder = Request::builder().method(method.clone()).uri(uri);
                let payload = if let Some(b) = body {
                    let bytes = serde_json::to_vec(b).context("serialising request body")?;
                    builder = builder.header(hyper::header::CONTENT_TYPE, "application/json");
                    Full::new(Bytes::from(bytes))
                } else {
                    Full::new(Bytes::new())
                };
                let req = builder.body(payload).context("building UDS request")?;
                let resp = self.uds_client.request(req).await.map_err(|e| {
                    anyhow::Error::new(Unreachable(format!("{}: {e}", socket.display())))
                })?;
                let status = resp.status();
                let body = resp
                    .into_body()
                    .collect()
                    .await
                    .context("reading UDS response body")?
                    .to_bytes();
                (status, body.to_vec())
            }
        };

        if !status.is_success() {
            return Err(ApiError {
                status: status.as_u16(),
                method: method.to_string(),
                path: full_path,
                body: String::from_utf8_lossy(&bytes).into_owned(),
            }
            .into());
        }
        Ok(bytes)
    }
}

/// Pick a transport for same-host use. Tries UDS first (Admin bypass),
/// falls back to TCP on `http://127.0.0.1:<port>` with the supplied token.
///
/// Returns an error if neither transport is reachable.
pub async fn pick_local(
    socket_path: &Path,
    tcp_fallback_url: &str,
    token: Option<String>,
) -> Result<Client> {
    if socket_path.exists() {
        let c = Client::new(Transport::Uds {
            socket: socket_path.to_path_buf(),
        });
        match c.probe().await {
            Ok(()) => return Ok(c),
            Err(e) => {
                let msg = format!("{e}");
                if msg.contains("Permission denied") || msg.contains("EACCES") {
                    tracing::warn!(
                        "UDS at {} is present but not accessible — check \
                         homecore-admin group membership. Falling back to TCP.",
                        socket_path.display()
                    );
                } else {
                    tracing::debug!("UDS probe failed ({e}); falling back to TCP");
                }
            }
        }
    }

    let c = Client::new(Transport::Tcp {
        base_url: tcp_fallback_url.trim_end_matches('/').to_string(),
        token,
    });
    c.probe()
        .await
        .with_context(|| format!("TCP fallback at {tcp_fallback_url} unreachable"))?;
    Ok(c)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// A homeCore that answers one request with `response`, on a port of its
    /// own on this machine.
    async fn answering(response: &'static str) -> Client {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut seen = Vec::new();
            let mut buf = [0u8; 1024];
            // The request has no body: it ends at the blank line.
            while !seen.windows(4).any(|w| w == b"\r\n\r\n") {
                let n = socket.read(&mut buf).await.unwrap();
                if n == 0 {
                    break;
                }
                seen.extend_from_slice(&buf[..n]);
            }
            socket.write_all(response.as_bytes()).await.unwrap();
            socket.shutdown().await.unwrap();
        });
        Client::new(Transport::Tcp {
            base_url: format!("http://{addr}"),
            token: None,
        })
    }

    /// `delete` answered `Ok` whatever homeCore said, so `api-key revoke` and
    /// `user delete` printed success for a key or a user that was still there.
    #[tokio::test]
    async fn a_refused_delete_is_an_error() {
        let client = answering(
            "HTTP/1.1 403 Forbidden\r\ncontent-type: application/json\r\n\
             content-length: 21\r\nconnection: close\r\n\r\n{\"error\":\"forbidden\"}",
        )
        .await;
        let e = client.delete("/auth/users/1").await.unwrap_err();
        let api = e.downcast_ref::<ApiError>().expect("an ApiError");
        assert_eq!(api.status, 403);
        assert!(api.body.contains("forbidden"), "{}", api.body);
    }

    #[tokio::test]
    async fn a_delete_nothing_answers_is_an_error() {
        // A port nothing listens on: bound, then let go.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);
        let client = Client::new(Transport::Tcp {
            base_url: format!("http://{addr}"),
            token: None,
        });
        let e = client.delete("/auth/users/1").await.unwrap_err();
        assert!(e.downcast_ref::<Unreachable>().is_some(), "{e:#}");
    }

    /// A delete that worked is still `Ok`, with or without a body, and
    /// whatever the body holds.
    #[tokio::test]
    async fn a_delete_that_worked_is_ok_whatever_the_body() {
        let empty = answering("HTTP/1.1 204 No Content\r\nconnection: close\r\n\r\n").await;
        empty.delete("/auth/users/1").await.unwrap();
        let text = answering(
            "HTTP/1.1 200 OK\r\ncontent-type: text/plain\r\ncontent-length: 7\r\n\
             connection: close\r\n\r\ndeleted",
        )
        .await;
        text.delete("/auth/users/1").await.unwrap();
    }
}
