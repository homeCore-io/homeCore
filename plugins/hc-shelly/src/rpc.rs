use anyhow::{bail, ensure, Context, Result};
use digest_auth::{AuthContext, WwwAuthenticateHeader};
use reqwest::{header, Client, StatusCode, Url};
use serde_json::{json, Value};
use std::fmt;
use std::time::Duration;

const MAX_RPC_ERROR_MESSAGE_CHARS: usize = 160;

#[derive(Debug)]
pub enum ShellyError {
    Auth(String),
    WrongModel {
        detail: String,
    },
    RpcRejected {
        method: String,
        code: i64,
        message: Option<String>,
    },
}

impl fmt::Display for ShellyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Auth(msg) => f.write_str(msg),
            Self::WrongModel { detail } => {
                write!(f, "host is not a Shelly Dimmer Gen3 ({detail})")
            }
            Self::RpcRejected {
                method,
                code,
                message: Some(message),
            } => write!(f, "{method} rejected (code {code}): {message}"),
            Self::RpcRejected {
                method,
                code,
                message: None,
            } => write!(f, "{method} rejected (code {code})"),
        }
    }
}

impl std::error::Error for ShellyError {}

pub fn shelly_error(err: &anyhow::Error) -> Option<&ShellyError> {
    err.chain().find_map(|c| c.downcast_ref::<ShellyError>())
}

pub fn sanitize_rpc_message(raw: &str) -> Option<String> {
    let mut out = String::new();
    let mut prev_space = true;
    let mut count = 0;
    for ch in raw.chars() {
        let normalized = if ch.is_control() || ch.is_whitespace() {
            ' '
        } else {
            ch
        };
        if normalized == ' ' {
            if !prev_space {
                if count >= MAX_RPC_ERROR_MESSAGE_CHARS {
                    break;
                }
                out.push(' ');
                count += 1;
                prev_space = true;
            }
        } else {
            if count >= MAX_RPC_ERROR_MESSAGE_CHARS {
                break;
            }
            out.push(normalized);
            count += 1;
            prev_space = false;
        }
    }
    let trimmed = out.trim_end().to_string();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed)
    }
}

pub fn rpc_error(method: &str, err: &Value) -> anyhow::Error {
    let code = err.get("code").and_then(Value::as_i64).unwrap_or(-1);
    if code == 401 {
        return ShellyError::Auth("device rejected admin password".into()).into();
    }
    let message = err
        .get("message")
        .and_then(Value::as_str)
        .and_then(sanitize_rpc_message);
    ShellyError::RpcRejected {
        method: method.into(),
        code,
        message,
    }
    .into()
}

pub fn make_client_id() -> String {
    // MQTT 3.1.1 guarantees client IDs up to 23 bytes: 10 ("hc-shelly-") + 12 hex = 22 bytes.
    let random = rand::random::<u64>() & 0x0000_ffff_ffff_ffff;
    format!("hc-shelly-{random:012x}")
}

pub fn base_url(host: &str) -> Result<Url> {
    ensure!(!host.trim().is_empty(), "Shelly host is required");
    let url = Url::parse(&format!("http://{host}")).context("invalid Shelly host")?;
    ensure!(url.host_str().is_some() && url.username().is_empty() && url.password().is_none()
        && url.path() == "/" && url.query().is_none() && url.fragment().is_none(),
        "host must be an IP address or hostname, optionally with a port; no URL, path or credentials");
    Ok(url)
}

pub struct Http {
    client: Client,
    base: Url,
    password: String,
    // Reuse the nonce and increment its count; firmware 2.x rate-limits fresh challenges.
    challenge: Option<WwwAuthenticateHeader>,
}

impl Http {
    pub fn new(host: &str, password: &str, timeout: Duration) -> Result<Self> {
        Ok(Self {
            client: Client::builder()
                .timeout(timeout)
                .redirect(reqwest::redirect::Policy::none())
                .no_proxy()
                .build()?,
            base: base_url(host)?,
            password: password.into(),
            challenge: None,
        })
    }

    pub async fn call(&mut self, method: &str, params: Value) -> Result<Value> {
        let mut url = self.base.join(&format!("rpc/{method}"))?;
        if let Some(params) = params.as_object() {
            let mut query = url.query_pairs_mut();
            for (key, value) in params {
                query.append_pair(key, &value.to_string());
            }
        }
        let uri = match url.query() {
            Some(query) => format!("{}?{query}", url.path()),
            None => url.path().into(),
        };
        // Only retry an authentication challenge. Never retry a timed-out command.
        for attempt in 0..2 {
            let mut request = self.client.get(url.clone());
            if let Some(challenge) = self.challenge.as_mut() {
                let context = AuthContext::new("admin", &self.password, &uri);
                request = request.header(
                    header::AUTHORIZATION,
                    challenge.respond(&context)?.to_string(),
                );
            }
            let response = request
                .send()
                .await
                .context("Shelly RPC connection failed")?;
            let status = response.status();
            if status == StatusCode::UNAUTHORIZED {
                if attempt == 0 {
                    if self.password.is_empty() {
                        return Err(
                            ShellyError::Auth("device requires its admin password".into()).into(),
                        );
                    }
                    let challenge = response
                        .headers()
                        .get(header::WWW_AUTHENTICATE)
                        .ok_or_else(|| {
                            ShellyError::Auth("device omitted authentication challenge".into())
                        })?
                        .to_str()
                        .map_err(|_| {
                            ShellyError::Auth("invalid authentication challenge".into())
                        })?;
                    self.challenge = Some(digest_auth::parse(challenge).map_err(|_| {
                        ShellyError::Auth("invalid digest authentication challenge".into())
                    })?);
                    continue;
                }
                self.challenge = None;
                return Err(ShellyError::Auth("device rejected admin password".into()).into());
            }

            if !status.is_success() {
                if let Ok(body) = response.bytes().await {
                    if let Ok(value) = serde_json::from_slice::<Value>(&body) {
                        if let Some(err) = value.get("error") {
                            return Err(rpc_error(method, err));
                        }
                        if value.get("code").is_some() && value.get("message").is_some() {
                            return Err(rpc_error(method, &value));
                        }
                    }
                }
                bail!("Shelly RPC HTTP error (status {})", status.as_u16());
            }

            let value: Value = response.json().await.context("invalid Shelly RPC JSON")?;
            if let Some(error) = value.get("error") {
                return Err(rpc_error(method, error));
            }
            if value.get("code").is_some() && value.get("message").is_some() {
                return Err(rpc_error(method, &value));
            }
            return Ok(value);
        }
        Err(ShellyError::Auth("device rejected admin password".into()).into())
    }
}

pub struct ShellyClient {
    pub mac: String,
    channel: crate::transport::Channel,
    source: String,
    password: String,
    rpc_timeout: Duration,
}

impl ShellyClient {
    pub async fn connect_with_timeouts(
        device: &crate::config::DeviceEntry,
        broker: &crate::config::Mqtt,
        connect_timeout: Duration,
        rpc_timeout: Duration,
    ) -> Result<Self> {
        let source =
            if device.transport == crate::config::Transport::Mqtt && broker.embedded.is_some() {
                format!("shelly/{}", make_client_id())
            } else {
                make_client_id()
            };
        let channel = tokio::time::timeout(
            connect_timeout,
            crate::transport::Channel::connect(device, broker, &source, rpc_timeout),
        )
        .await
        .context("device connection timed out")??;
        let mut client = Self {
            mac: String::new(),
            channel,
            source,
            password: device.password.clone(),
            rpc_timeout,
        };
        client.mac = device.expected_mac.clone().unwrap_or_default();
        client.verify_device().await?;
        Ok(client)
    }

    #[cfg(test)]
    pub async fn connect(
        device: &crate::config::DeviceEntry,
        broker: &crate::config::Mqtt,
    ) -> Result<Self> {
        Self::connect_with_timeouts(
            device,
            broker,
            Duration::from_secs(5),
            Duration::from_secs(6),
        )
        .await
    }

    #[cfg(test)]
    fn new(host: &str, password: &str) -> Result<Self> {
        let rpc_timeout = Duration::from_secs(5);
        Ok(Self {
            mac: String::new(),
            channel: crate::transport::Channel::Http(Box::new(Http::new(
                host,
                password,
                rpc_timeout,
            )?)),
            source: "test".into(),
            password: password.into(),
            rpc_timeout,
        })
    }

    async fn call(&mut self, method: &str, params: Value) -> Result<Value> {
        tokio::time::timeout(
            self.rpc_timeout,
            self.channel
                .call(&self.source, &self.password, method, params),
        )
        .await
        .context("RPC timed out")?
    }

    pub async fn changed(&mut self) -> Result<()> {
        self.channel.changed().await
    }

    pub async fn verify_device(&mut self) -> Result<()> {
        let info = self.call("Shelly.GetDeviceInfo", json!({})).await?;
        let gen = info.get("gen").and_then(Value::as_u64);
        let app = info.get("app").and_then(Value::as_str);
        if gen == Some(3) && app == Some("DimmerG3") {
            let mac = info["mac"]
                .as_str()
                .unwrap_or_default()
                .replace([':', '-'], "")
                .to_ascii_lowercase();
            ensure!(
                mac.len() == 12 && mac.bytes().all(|b| b.is_ascii_hexdigit()),
                "missing or invalid Shelly MAC"
            );
            if !self.mac.is_empty() && self.mac != mac {
                return Err(ShellyError::WrongModel {
                    detail: format!(
                        "device changed from {} to {mac}; restart to register the replacement",
                        self.mac
                    ),
                }
                .into());
            }
            self.mac = mac;
            return Ok(());
        }
        let detail = match (gen, app.and_then(sanitize_rpc_message)) {
            (Some(g), Some(a)) => format!("reported gen {g}, app {a}"),
            (Some(g), None) => format!("reported gen {g}"),
            (None, Some(a)) => format!("reported app {a}"),
            (None, None) => "missing gen/app fields".into(),
        };
        Err(ShellyError::WrongModel { detail }.into())
    }

    pub async fn status(&mut self) -> Result<Value> {
        state_from_status(&self.call("Light.GetStatus", json!({"id": 0})).await?)
    }

    pub async fn send_command(&mut self, (method, params): (&str, Value)) -> Result<()> {
        // A stateless endpoint may now point at different hardware.
        if !self.mac.is_empty()
            && !matches!(
                self.channel,
                crate::transport::Channel::Rpc {
                    wire: crate::transport::Wire::Ws(_),
                    ..
                }
            )
        {
            self.verify_device().await?;
        }
        self.call(method, params).await?;
        Ok(())
    }

    #[cfg(test)]
    pub async fn set(&mut self, command: (&str, Value)) -> Result<Value> {
        self.send_command(command).await?;
        // Read hardware state; a successful request alone is not the resulting state.
        self.status().await
    }
}

pub fn command(payload: &Value) -> Result<(&'static str, Value)> {
    ensure!(payload.is_object(), "command must be a JSON object");
    let fields = plugin_sdk_rs::command_fields(payload);
    if let Some(action) = fields.get("action") {
        ensure!(
            action == "toggle"
                && fields.get("on").is_none()
                && fields.get("brightness_pct").is_none(),
            "invalid or ambiguous action"
        );
        return Ok(("Light.Toggle", json!({"id": 0})));
    }
    Ok(("Light.Set", command_params(&fields)?))
}

fn command_params(object: &serde_json::Map<String, Value>) -> Result<Value> {
    let mut params = json!({"id": 0});
    if let Some(on) = object.get("on") {
        params["on"] = json!(on.as_bool().context("on must be boolean")?);
    }
    if let Some(brightness) = object.get("brightness_pct") {
        let brightness = brightness
            .as_f64()
            .context("brightness_pct must be numeric")?;
        ensure!(
            (0.0..=100.0).contains(&brightness) && brightness.fract() == 0.0,
            "brightness_pct must be an integer from 0 to 100"
        );
        if brightness == 0.0 {
            params["on"] = json!(false);
        } else {
            params["brightness"] = json!(brightness as u8);
        }
    }
    if let Some(ms) = object.get("transition_ms") {
        let ms = ms
            .as_u64()
            .context("transition_ms must be a nonnegative integer")?;
        params["transition_duration"] = json!(ms as f64 / 1000.0);
    }
    ensure!(
        params.get("on").is_some() || params.get("brightness").is_some(),
        "command needs on or brightness_pct"
    );
    Ok(params)
}

pub fn state_from_status(status: &Value) -> Result<Value> {
    let on = status["output"].as_bool().context("status lacks output")?;
    let brightness = status["brightness"]
        .as_f64()
        .context("status lacks brightness")?;
    ensure!(
        brightness.is_finite() && (0.0..=100.0).contains(&brightness),
        "invalid device brightness"
    );
    Ok(json!({"on": on, "brightness_pct": brightness.round() as u64}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{extract::Query, routing::get, Json, Router};
    use std::collections::HashMap;

    #[test]
    fn client_id_fits_mqtt_311_23_byte_limit() {
        for _ in 0..16 {
            let id = make_client_id();
            assert!(id.starts_with("hc-shelly-"), "unexpected id: {id}");
            assert!(id.len() <= 23, "client id exceeds 23 bytes: {id}");
        }
    }

    #[test]
    fn commands_validate_types_and_preserve_explicit_power() {
        assert_eq!(
            command(&json!({"on":true,"brightness_pct":0,"transition_ms":1500}))
                .unwrap()
                .1,
            json!({"id":0,"on":false,"transition_duration":1.5})
        );
        assert!(command(&json!({"on":true,"transition_ms":-1})).is_err());
        assert_eq!(
            command(&json!({
                "on": false,
                "brightness_pct": 70,
                "_hc": {"command_id": "cmd-1"},
                "correlation_id": "corr-1"
            }))
            .unwrap(),
            ("Light.Set", json!({"id":0,"on":false,"brightness":70}))
        );
        assert_eq!(
            command(&json!({"brightness_pct": 0})).unwrap(),
            ("Light.Set", json!({"id":0,"on":false}))
        );
        assert_eq!(
            command(&json!({
                "action": "toggle",
                "_hc": {"command_id": "cmd-2"}
            }))
            .unwrap(),
            ("Light.Toggle", json!({"id":0}))
        );
        for bad in [
            json!({}),
            json!({"on":"true"}),
            json!({"brightness_pct":101}),
            json!({"brightness_pct":-1}),
            json!({"brightness_pct":1.5}),
            json!({"action":"toggle","on":true}),
            json!({"action":"explode"}),
            json!("not-an-object"),
        ] {
            assert!(command(&bad).is_err(), "accepted {bad}");
        }
    }

    #[test]
    fn off_light_keeps_its_reported_brightness() {
        assert_eq!(
            state_from_status(&json!({"output":false,"brightness":75,"source":"button"})).unwrap(),
            json!({"on":false,"brightness_pct":75})
        );
        assert!(state_from_status(&json!({"output":false})).is_err());
    }

    #[test]
    fn rejects_hosts_with_paths_or_credentials() {
        for host in [
            "",
            "http://192.168.1.1",
            "user:secret@192.168.1.1",
            "192.168.1.1/path",
            "192.168.1.1?foo",
        ] {
            assert!(base_url(host).is_err(), "accepted {host}");
        }
        assert!(base_url("192.168.1.1:8080").is_ok());
    }

    #[test]
    fn sanitizes_non_401_rpc_error_messages_and_hides_401_challenge() {
        let err = rpc_error(
            "Light.Set",
            &json!({"code": -109, "message": "Output\r\n\tnot\x07 calibrated   "}),
        );
        assert_eq!(
            err.to_string(),
            "Light.Set rejected (code -109): Output not calibrated"
        );
        assert!(matches!(
            shelly_error(&err),
            Some(ShellyError::RpcRejected { code: -109, .. })
        ));

        let long_msg = "x".repeat(300);
        let long_err = rpc_error("Light.Set", &json!({"code": -103, "message": long_msg}));
        assert!(long_err.to_string().len() < 220);

        let auth_err = rpc_error(
            "Light.Set",
            &json!({"code": 401, "message": "{\"auth_type\":\"digest\",\"nonce\":\"secret-nonce\"}"}),
        );
        assert!(matches!(
            shelly_error(&auth_err),
            Some(ShellyError::Auth(_))
        ));
        assert!(!auth_err.to_string().contains("secret-nonce"));
    }

    #[tokio::test]
    async fn controls_and_reads_back_over_real_http() {
        let app = Router::new()
            .route(
                "/rpc/Shelly.GetDeviceInfo",
                get(|| async { Json(json!({"mac":"AB1122334455","gen":3,"app":"DimmerG3"})) }),
            )
            .route(
                "/rpc/Light.Set",
                get(|Query(q): Query<HashMap<String, String>>| async move {
                    assert_eq!(q.get("id").unwrap(), "0");
                    assert_eq!(q.get("brightness").unwrap(), "60");
                    Json(json!({"was_on":false}))
                }),
            )
            .route(
                "/rpc/Light.GetStatus",
                get(|| async { Json(json!({"output":true,"brightness":60})) }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let host = listener.local_addr().unwrap().to_string();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut client = ShellyClient::new(&host, "").unwrap();
        client.verify_device().await.unwrap();
        assert_eq!(
            client
                .set(command(&json!({"brightness_pct":60})).unwrap())
                .await
                .unwrap(),
            json!({"on":true,"brightness_pct":60})
        );
        server.abort();
    }

    #[tokio::test]
    async fn digest_authenticates_reuses_nonce_recovers_stale_nonce_and_rejects_bad_password() {
        use axum::http::HeaderMap;
        use sha2::{Digest, Sha256};
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };
        let challenges = Arc::new(AtomicUsize::new(0));
        let requests = Arc::new(AtomicUsize::new(0));
        let challenge_count = challenges.clone();
        let request_count = requests.clone();
        let app = Router::new().route("/rpc/Light.GetStatus", get(move |headers: HeaderMap| {
            let challenges = challenge_count.clone();
            let requests = request_count.clone();
            async move {
                let Some(header) = headers.get(header::AUTHORIZATION) else {
                    challenges.fetch_add(1, Ordering::SeqCst);
                    return (StatusCode::UNAUTHORIZED, [(header::WWW_AUTHENTICATE,
                        "Digest realm=\"shelly-test\", nonce=\"nonce-1\", algorithm=SHA-256, qop=\"auth\"")], Json(json!({})));
                };
                let auth = digest_auth::AuthorizationHeader::parse(header.to_str().unwrap()).unwrap();
                let count = requests.fetch_add(1, Ordering::SeqCst) + 1;
                // Force stale nonce on the 3rd authenticated request (still sending nonce-1).
                if count == 3 && auth.nonce == "nonce-1" {
                    challenges.fetch_add(1, Ordering::SeqCst);
                    return (StatusCode::UNAUTHORIZED, [(header::WWW_AUTHENTICATE,
                        "Digest realm=\"shelly-test\", nonce=\"nonce-2\", algorithm=SHA-256, qop=\"auth\"")], Json(json!({})));
                }
                if count <= 2 {
                    assert_eq!(auth.nonce, "nonce-1");
                    assert_eq!(auth.nc as usize, count);
                } else if count == 4 {
                    assert_eq!(auth.nonce, "nonce-2");
                    assert_eq!(auth.nc as usize, 1);
                }
                assert_eq!(auth.uri, "/rpc/Light.GetStatus?id=0");
                let hash = |s: &str| format!("{:x}", Sha256::digest(s.as_bytes()));
                let ha1 = hash("admin:shelly-test:secret");
                let ha2 = hash("GET:/rpc/Light.GetStatus?id=0");
                let expected = hash(&format!("{ha1}:{}:{:08x}:{}:auth:{ha2}", auth.nonce, auth.nc, auth.cnonce.unwrap()));
                if auth.response != expected {
                    return (StatusCode::UNAUTHORIZED, [(header::WWW_AUTHENTICATE,
                        "Digest realm=\"shelly-test\", nonce=\"nonce-2\", algorithm=SHA-256, qop=\"auth\"")], Json(json!({})));
                }
                (StatusCode::OK, [(header::WWW_AUTHENTICATE, "")], Json(json!({"output":false,"brightness":40})))
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let host = listener.local_addr().unwrap().to_string();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut client = ShellyClient::new(&host, "secret").unwrap();
        client.status().await.unwrap();
        client.status().await.unwrap();
        assert_eq!(challenges.load(Ordering::SeqCst), 1);
        assert_eq!(requests.load(Ordering::SeqCst), 2);

        // 3rd call triggers stale nonce -> transparently re-authenticates with nonce-2.
        client.status().await.unwrap();
        assert_eq!(challenges.load(Ordering::SeqCst), 2);
        assert_eq!(requests.load(Ordering::SeqCst), 4);

        // Missing password fails immediately with Auth error.
        let missing_err = ShellyClient::new(&host, "")
            .unwrap()
            .status()
            .await
            .unwrap_err();
        assert!(matches!(
            shelly_error(&missing_err),
            Some(ShellyError::Auth(_))
        ));
        assert!(missing_err
            .to_string()
            .contains("requires its admin password"));

        // Wrong password fails with Auth error and never leaks the password.
        let bad_err = ShellyClient::new(&host, "wrong-secret-pw")
            .unwrap()
            .status()
            .await
            .unwrap_err();
        assert!(matches!(shelly_error(&bad_err), Some(ShellyError::Auth(_))));
        assert!(!bad_err.to_string().contains("wrong-secret-pw"));

        server.abort();
    }

    #[tokio::test]
    async fn rpc_errors_do_not_become_successful_state_and_keep_safe_message() {
        let app = Router::new().route(
            "/rpc/Light.Set",
            get(|| async {
                (
                    StatusCode::BAD_REQUEST,
                    Json(json!({"code":-109,"message":"Output not calibrated"})),
                )
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let host = listener.local_addr().unwrap().to_string();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let err = ShellyClient::new(&host, "")
            .unwrap()
            .set(command(&json!({"on":true})).unwrap())
            .await
            .unwrap_err();
        assert!(matches!(
            shelly_error(&err),
            Some(ShellyError::RpcRejected { code: -109, .. })
        ));
        assert!(err.to_string().contains("Output not calibrated"));
        server.abort();
    }
}
