//! Asking core what this runtime should be running, and fetching it.
//!
//! Core holds the desired state; the runtime pulls it. Pull rather than push
//! because the container is the side that may vanish and come back on a
//! different address: a runtime that lost its volume asks again, and core does
//! not need to have noticed anything.
//!
//! Every call authenticates with the runtime's secret from its key, which identifies
//! exactly one runtime. There is no request here that could name someone else's.

use anyhow::{bail, Context, Result};
use hc_api_types::plugin_runtimes::{
    HelloRequest, HelloResponse, InstallReport, InstallStep, InterpreterRef,
};
use serde::Deserialize;
use sha2::{Digest, Sha256};

/// One plugin core says belongs on this runtime.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct Desired {
    pub plugin_id: String,
    /// The package it runs (`plugin.zwave` for a second copy,
    /// `plugin.zwave-2`). Absent from cores before 0.3.2: then `plugin_id`.
    #[serde(default)]
    pub package: Option<String>,
    pub version: String,
    /// Hex sha256 of the artifact bytes, as core verified them.
    pub sha256: String,
    /// The plugin's config, already rendered by core, including its minted
    /// broker credential. Written as is, except that a `[homecore] broker_host`
    /// unreachable from the container is replaced (see `broker.rs`).
    pub config: String,
    /// The interpreter to make its environment from, chosen by core from the
    /// signed index.
    #[serde(default)]
    pub interpreter: Option<InterpreterRef>,
    /// The engines it starts beside itself (Zigbee2MQTT for the Zigbee
    /// plugin), in an interpreter's shape. Absent from cores before engines.
    #[serde(default)]
    pub engines: Vec<InterpreterRef>,
    /// Whether to run it contained: kept to its own folder here, with a
    /// short environment. Absent from cores before containment: then not.
    #[serde(default)]
    pub contained: bool,
    /// From a source, not homeCore's own registry. Its package is then
    /// unpacked strictly, it runs only on the interpreter named here, and it
    /// gets what `asks` lists and no more.
    #[serde(default)]
    pub from_source: bool,
    /// What homeCore says it may have beyond its own folder, from the
    /// source's signed index. None: what its package says (homeCore's own).
    #[serde(default)]
    pub asks: Option<hc_api_types::plugin_runtimes::PlacedAsks>,
}

impl Desired {
    /// The package it runs: what its artifact calls itself.
    pub fn package(&self) -> &str {
        self.package.as_deref().unwrap_or(&self.plugin_id)
    }

    /// The directory this placement installs into: its version, its
    /// interpreter and its engines. A change of any is a new install.
    pub fn install_key(&self) -> String {
        let engines: Vec<(&str, &str)> = self
            .engines
            .iter()
            .map(|e| (e.kind.as_str(), e.version.as_str()))
            .collect();
        crate::install::install_key(
            &self.version,
            self.interpreter
                .as_ref()
                .map(|i| (i.kind.as_str(), i.version.as_str())),
            &engines,
        )
    }
}

#[derive(Debug, Deserialize)]
struct PlacementsBody {
    #[serde(default)]
    placements: Vec<Desired>,
}

/// homeCore no longer knows the key: its login was reset, or the runtime was
/// removed. Different from homeCore being unreachable, which leaves everything
/// running: a refused key means this runtime should stop what it hosts and wait
/// for a new one.
#[derive(Debug)]
pub struct KeyRefused(pub String);

impl std::fmt::Display for KeyRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "homeCore refused the key: {}", self.0)
    }
}

impl std::error::Error for KeyRefused {}

pub struct CoreClient {
    http: reqwest::Client,
    base_url: String,
    runtime_id: String,
    secret: String,
    /// Set once a homeCore too old to take install progress has said so, so
    /// it is asked once and not at every step.
    no_progress: std::sync::atomic::AtomicBool,
    /// Set once a homeCore too old to take containment reports has said so.
    no_containment: std::sync::atomic::AtomicBool,
}

impl CoreClient {
    pub fn new(
        http: reqwest::Client,
        base_url: impl Into<String>,
        runtime_id: impl Into<String>,
        secret: impl Into<String>,
    ) -> Self {
        Self {
            http,
            base_url: base_url.into().trim_end_matches('/').to_string(),
            runtime_id: runtime_id.into(),
            secret: secret.into(),
            no_progress: std::sync::atomic::AtomicBool::new(false),
            no_containment: std::sync::atomic::AtomicBool::new(false),
        }
    }

    /// What core says should be running here.
    /// Check in: prove the key works and say what this runtime runs on.
    ///
    /// The error names what to do about it, because the runtime's page shows
    /// it to the operator as it is.
    pub async fn hello(&self, req: &HelloRequest) -> Result<HelloResponse> {
        let url = format!(
            "{}/api/v1/plugin-runtimes/{}/hello",
            self.base_url, self.runtime_id
        );
        let resp = self
            .http
            .post(&url)
            .bearer_auth(&self.secret)
            .json(req)
            .send()
            .await
            .map_err(|e| {
                anyhow::anyhow!(
                    "couldn't reach homeCore at {}: {}",
                    self.base_url,
                    e.without_url()
                )
            })?;
        let status = resp.status();
        if status.is_success() {
            return resp.json().await.context("reading homeCore's answer");
        }
        // Core's own words where it has them: they say which of the key, the
        // language or the feature switch is the problem.
        let body = resp.text().await.unwrap_or_default();
        let said = serde_json::from_str::<serde_json::Value>(&body)
            .ok()
            .and_then(|v| v.get("error").and_then(|e| e.as_str()).map(str::to_string));
        if status == reqwest::StatusCode::UNAUTHORIZED {
            return Err(KeyRefused(
                said.unwrap_or_else(|| "homeCore doesn't know this key".into()),
            )
            .into());
        }
        match (status, said) {
            (_, Some(said)) => bail!("homeCore refused the key: {said}"),
            (reqwest::StatusCode::NOT_FOUND, None) => bail!(
                "{} answered, but has no plugin runtimes there; check the address in the key",
                self.base_url
            ),
            (status, None) => bail!("homeCore answered {status}"),
        }
    }

    /// Tell homeCore how each hosted plugin runs: contained with what in
    /// force, not contained, or not started because it could not be. Sent
    /// whole. False when homeCore did not take it, to send again.
    pub async fn containment(
        &self,
        said: &hc_api_types::plugin_runtimes::ContainmentReports,
    ) -> bool {
        use std::sync::atomic::Ordering;
        if self.no_containment.load(Ordering::Relaxed) {
            return true;
        }
        let url = format!(
            "{}/api/v1/plugin-runtimes/{}/containment",
            self.base_url, self.runtime_id
        );
        let sent = self
            .http
            .post(&url)
            .bearer_auth(&self.secret)
            .timeout(std::time::Duration::from_secs(5))
            .json(said)
            .send()
            .await;
        match sent {
            Ok(r) if r.status().is_success() => true,
            Ok(r) if matches!(r.status().as_u16(), 404 | 405) => {
                self.no_containment.store(true, Ordering::Relaxed);
                tracing::info!(
                    "homeCore did not take how the plugins here are contained ({}): it is older \
                     than plugin sources, or no longer knows this runtime. Plugins run as placed all the same; it is not told \
                     again until this runtime restarts",
                    r.status()
                );
                true
            }
            Ok(r) => {
                tracing::warn!(
                    "homeCore answered {} to how the plugins here are contained; it is told \
                     again at the next check-in",
                    r.status()
                );
                false
            }
            Err(e) => {
                tracing::warn!(
                    "Could not tell homeCore how the plugins here are contained: {}. It is told \
                     again at the next check-in",
                    e.without_url()
                );
                false
            }
        }
    }

    /// Tell homeCore which step of installing a plugin this runtime is on, for
    /// the admin watching it in the Catalog. The install does not depend on
    /// it: a report that cannot be sent is logged and the install goes on.
    pub async fn progress(
        &self,
        plugin_id: &str,
        step: InstallStep,
        item: Option<&InterpreterRef>,
        error: Option<String>,
    ) {
        use std::sync::atomic::Ordering;
        if self.no_progress.load(Ordering::Relaxed) {
            return;
        }
        let report = InstallReport {
            plugin_id: plugin_id.to_string(),
            step,
            kind: item.map(|i| i.kind.clone()),
            version: item.map(|i| i.version.clone()),
            error,
        };
        let url = format!(
            "{}/api/v1/plugin-runtimes/{}/progress",
            self.base_url, self.runtime_id
        );
        let sent = self
            .http
            .post(&url)
            .bearer_auth(&self.secret)
            .timeout(std::time::Duration::from_secs(5))
            .json(&report)
            .send()
            .await;
        match sent {
            Ok(r) if r.status().is_success() => {}
            Ok(r) if matches!(r.status().as_u16(), 404 | 405) => {
                self.no_progress.store(true, Ordering::Relaxed);
                tracing::info!(
                    "homeCore did not take the install progress of {plugin_id} ({}): it is older \
                     than 0.3.23 or no longer places that plugin here. The install goes on; \
                     progress is not reported again until this runtime restarts",
                    r.status()
                );
            }
            Ok(r) => tracing::warn!(
                "homeCore answered {} to the install progress of {plugin_id} ({}); the install goes on",
                r.status(), step.word()
            ),
            Err(e) => tracing::warn!(
                "Could not tell homeCore the install progress of {plugin_id} ({}): {}. The install goes on",
                step.word(), e.without_url()
            ),
        }
    }

    pub async fn placements(&self) -> Result<Vec<Desired>> {
        let url = format!(
            "{}/api/v1/plugin-runtimes/{}/placements",
            self.base_url, self.runtime_id
        );
        let resp = self
            .http
            .get(&url)
            .bearer_auth(&self.secret)
            .send()
            .await
            .context("asking core for placements")?;

        // A 404 here is core saying it does not know this key: the login was
        // reset or the runtime removed while the container kept running. Worth
        // its own message, since it is a decision an admin made.
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            bail!(
                "homeCore no longer knows this key: its login was reset, or the runtime \
                 was removed. Paste a new key on this runtime's page."
            );
        }
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            bail!("core answered {status} for placements: {body}");
        }
        Ok(resp
            .json::<PlacementsBody>()
            .await
            .context("parsing the placement list")?
            .placements)
    }

    /// Fetch one placement's artifact, verified against the digest core gave.
    ///
    /// The check is deliberately only the sha256. Index signatures are verified
    /// in core, once, rather than reimplemented in every language a runtime is
    /// written in — see `docs/pluginRuntimesPlan.md`. What this catches is a
    /// truncated or corrupted transfer, which is the failure that actually
    /// happens between two processes on the same network.
    pub async fn artifact(&self, plugin_id: &str, expected_sha256: &str) -> Result<Vec<u8>> {
        let url = format!(
            "{}/api/v1/plugin-runtimes/{}/artifacts/{}",
            self.base_url, self.runtime_id, plugin_id
        );
        self.fetch_verified(&url, plugin_id, expected_sha256).await
    }

    /// Fetch an interpreter a placement names, verified the same way.
    pub async fn interpreter(&self, interp: &InterpreterRef) -> Result<Vec<u8>> {
        let url = format!(
            "{}/api/v1/plugin-runtimes/{}/interpreters/{}/{}",
            self.base_url, self.runtime_id, interp.kind, interp.version
        );
        let what = format!("{} {}", interp.kind, interp.version);
        self.fetch_verified(&url, &what, &interp.sha256).await
    }

    /// Fetch an engine a placement names, verified the same way.
    pub async fn engine(&self, engine: &InterpreterRef) -> Result<Vec<u8>> {
        let url = format!(
            "{}/api/v1/plugin-runtimes/{}/engines/{}/{}",
            self.base_url, self.runtime_id, engine.kind, engine.version
        );
        let what = format!("{} {}", engine.kind, engine.version);
        self.fetch_verified(&url, &what, &engine.sha256).await
    }

    async fn fetch_verified(
        &self,
        url: &str,
        plugin_id: &str,
        expected_sha256: &str,
    ) -> Result<Vec<u8>> {
        let resp = self
            .http
            .get(url)
            .bearer_auth(&self.secret)
            // An interpreter is tens of megabytes; the client's default timeout
            // is sized for API calls.
            .timeout(std::time::Duration::from_secs(600))
            .send()
            .await
            .with_context(|| format!("fetching the artifact for {plugin_id}"))?;

        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            // homeCore's own words where it gave them: they say whether the
            // registry, the download or the checksum was the problem.
            let said = serde_json::from_str::<serde_json::Value>(&body)
                .ok()
                .and_then(|v| v.get("error").and_then(|e| e.as_str()).map(str::to_string));
            match said {
                Some(said) => bail!("homeCore could not hand over {plugin_id}: {said}"),
                None => bail!("homeCore answered {status} for {plugin_id}: {body}"),
            }
        }
        let bytes = resp
            .bytes()
            .await
            .with_context(|| format!("reading {plugin_id}'s artifact"))?
            .to_vec();

        verify_sha256(&bytes, expected_sha256).with_context(|| {
            format!(
                "verifying {plugin_id} {}",
                &expected_sha256[..8.min(expected_sha256.len())]
            )
        })?;
        Ok(bytes)
    }
}

/// Compare the bytes against a hex digest, case-insensitively.
pub fn verify_sha256(bytes: &[u8], expected: &str) -> Result<()> {
    let actual = hex::encode(Sha256::digest(bytes));
    if !actual.eq_ignore_ascii_case(expected.trim()) {
        bail!(
            "artifact digest mismatch: expected {expected}, received {actual} ({} bytes) — \
             the transfer was corrupted or truncated",
            bytes.len()
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_matching_digest_passes() {
        // sha256("hello")
        let expected = "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824";
        assert!(verify_sha256(b"hello", expected).is_ok());
    }

    /// Digests are written both ways by different tools; a case difference is
    /// not a corrupted download and must not be reported as one.
    #[test]
    fn case_does_not_matter() {
        let expected = "2CF24DBA5FB0A30E26E83B2AC5B9E29E1B161E5C1FA7425E73043362938B9824";
        assert!(verify_sha256(b"hello", expected).is_ok());
    }

    /// The message has to say what happened, because the operator's next
    /// question is whether to retry or to look at the registry.
    #[test]
    fn a_mismatch_says_both_digests_and_the_size() {
        let err = verify_sha256(b"hello", &"a".repeat(64)).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("2cf24dba"), "names what arrived: {msg}");
        assert!(msg.contains("aaaa"), "names what was expected: {msg}");
        assert!(
            msg.contains("5 bytes"),
            "size makes truncation obvious: {msg}"
        );
    }

    /// A truncated body is the realistic failure — the first bytes match and
    /// nothing else notices.
    #[test]
    fn a_truncated_body_is_caught() {
        let full = b"the whole artifact";
        let digest = hex::encode(Sha256::digest(full));
        assert!(verify_sha256(&full[..5], &digest).is_err());
    }

    /// Trailing whitespace round-trips through headers and files easily enough
    /// that it should not read as corruption.
    #[test]
    fn surrounding_whitespace_is_tolerated() {
        let expected = "  2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824\n";
        assert!(verify_sha256(b"hello", expected).is_ok());
    }

    #[test]
    fn the_base_url_keeps_no_trailing_slash() {
        let c = CoreClient::new(
            reqwest::Client::new(),
            "http://core:8080/",
            "rt-a",
            "hc_sk_x",
        );
        assert_eq!(c.base_url, "http://core:8080");
    }

    #[test]
    fn placements_parse_from_cores_shape() {
        let body: PlacementsBody = serde_json::from_value(serde_json::json!({
            "placements": [{
                "plugin_id": "plugin.foo",
                "version": "0.2.1",
                "sha256": "abc",
                "config": "id = \"plugin.foo\"\n",
                "placed_at": "2026-08-08T00:00:00Z",
            }]
        }))
        .expect("core's placement shape");
        assert_eq!(body.placements[0].plugin_id, "plugin.foo");
        assert_eq!(body.placements[0].version, "0.2.1");
    }

    /// A runtime with nothing on it yet gets an empty list, not an error.
    #[test]
    fn an_empty_list_parses() {
        let body: PlacementsBody =
            serde_json::from_value(serde_json::json!({ "placements": [] })).unwrap();
        assert!(body.placements.is_empty());
    }
}
