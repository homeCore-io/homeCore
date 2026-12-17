//! Signing in to Mysa: the actions the plugin's page calls, and a streaming
//! one for when the page isn't there.
//!
//! The page's way, [`Via::Relay`]:
//!
//! 1. `begin_link` with the page's own address. The plugin starts a PKCE
//!    sign-in and returns Mysa's address; the page sends the browser there.
//! 2. The person signs in and approves on Mysa's site. Mysa sends the browser
//!    to the relay page on homecore.io, which sends it back to the page with
//!    `code` and `state`.
//! 3. `complete_link` with them, within Mysa's 60 seconds. The plugin
//!    exchanges the code (only it has the verifier), then proves the token by
//!    listing the thermostats before saying it is linked. Mysa's API has no
//!    account call, so there is no account name to show.
//!
//! The fallback, [`Via::Loopback`]: Mysa sends the browser to
//! `127.0.0.1:8127`, where nothing answers, and the person pastes that address
//! into `complete_link` (or the streaming `link_account`) quickly.

use anyhow::Result;
use plugin_sdk_rs::{PluginNotices, StreamContext, StreamingAction};
use serde_json::{json, Value};
use std::sync::Arc;
use tracing::{info, warn};

use crate::api::MysaApi;
use crate::auth::{Auth, Returned, Via};
use crate::runtime::{
    Runtime, NOTICE_AUTH_REJECTED, NOTICE_NOT_LINKED, NOTICE_RELINK_DUE, NOTICE_SCOPE,
};

/// What the link and sign-out actions need to do their work.
#[derive(Clone)]
pub struct LinkHandle {
    pub auth: Arc<Auth>,
    pub api: MysaApi,
    pub notices: PluginNotices,
    /// Reads the account's thermostats as soon as it is linked, before the
    /// link reports back, so the page that asked lists them straight away.
    pub runtime: Arc<Runtime>,
}

impl LinkHandle {
    /// `begin_link {via, return_to}` → `{url, redirect_uri}`.
    pub fn begin(&self, params: &Value) -> Value {
        let via = Via::parse(params["via"].as_str());
        match self.auth.begin(via, params["return_to"].as_str()) {
            Ok(b) => json!({
                "status": "ok",
                "url": b.url,
                "redirect_uri": b.redirect_uri,
                "state": b.state,
            }),
            Err(e) => json!({ "status": "error", "error": e.to_string() }),
        }
    }

    /// `complete_link {code, state}` or `{pasted}` → linked, once proven.
    pub async fn complete(&self, params: &Value) -> Value {
        let back = match params["pasted"].as_str() {
            Some(p) => Returned::from_pasted(p),
            None => Returned {
                code: params["code"].as_str().map(str::to_owned),
                state: params["state"].as_str().map(str::to_owned),
                error: params["error"].as_str().map(str::to_owned),
            },
        };
        match self.finish(&back).await {
            Ok(v) => v,
            Err(e) => {
                warn!(
                    error = %e,
                    "Could not link the Mysa account from the plugin page: {e}. The page shows the error; start the sign-in again there"
                );
                json!({ "status": "error", "error": e.to_string() })
            }
        }
    }

    async fn finish(&self, back: &Returned) -> Result<Value> {
        self.auth.complete(back).await?;
        // Prove it before claiming it: a token Mysa won't accept would
        // otherwise show up as "linked, but no thermostats".
        let bearer = self.auth.bearer().await?;
        let devices = self
            .api
            .devices(&bearer)
            .await
            .map_err(|e| anyhow::anyhow!("Mysa didn't accept the sign-in: {e}"))?;
        for n in [
            NOTICE_NOT_LINKED,
            NOTICE_AUTH_REJECTED,
            NOTICE_RELINK_DUE,
            NOTICE_SCOPE,
        ] {
            self.notices.clear(n);
        }
        self.runtime.poll().await;
        info!(
            thermostats = devices.len(),
            "Linked to a Mysa account: Mysa accepted the sign-in and lists {} thermostats; they were read and published just now",
            devices.len()
        );
        Ok(json!({
            "status": "ok",
            "linked": true,
            "thermostats": devices.len(),
            "relink_due": self.auth.relink_due().map(|t| t.to_rfc3339()),
        }))
    }

    /// `sign_out` → forget the sign-in. Devices stay registered: signing out
    /// is usually a step in signing in again, and unregistering would take
    /// every rule and card with it.
    pub async fn sign_out(&self) -> Value {
        self.auth.sign_out().await;
        self.notices.clear(NOTICE_RELINK_DUE);
        info!("Signed out of Mysa as asked from the plugin page and cleared the stored tokens; thermostats are not read again until the account is linked again");
        json!({ "status": "ok", "signed_out": true })
    }
}

pub fn streaming_link(handle: LinkHandle) -> StreamingAction {
    StreamingAction::new("link_account", move |ctx, _params| {
        let h = handle.clone();
        async move { link_account(ctx, h).await }
    })
}

/// The generic action list's way in: open Mysa, paste the address back.
async fn link_account(ctx: StreamContext, h: LinkHandle) -> Result<()> {
    let begun = match h.auth.begin(Via::Loopback, None) {
        Ok(b) => b,
        Err(e) => return ctx.error(e.to_string()).await,
    };
    ctx.progress(
        None,
        Some("Waiting for you to sign in at Mysa"),
        Some(&begun.url),
    )
    .await?;
    let response = ctx
        .awaiting_user_with_schema(
            format!(
                "Open this link, sign in to Mysa and choose Allow:\n\n{}\n\nMysa then sends \
                 your browser to an address that won't load. That's expected: copy the whole \
                 address from the address bar and paste it here within a minute.",
                begun.url
            ),
            json!({ "pasted": { "type": "string", "required": true, "label": "The address you landed on" } }),
        )
        .await?;
    if ctx.is_canceled() {
        return ctx.canceled().await;
    }
    let pasted = response["pasted"].as_str().unwrap_or_default();
    ctx.progress(None, Some("Checking the sign-in with Mysa"), None)
        .await?;
    match h.finish(&Returned::from_pasted(pasted)).await {
        Ok(v) => ctx.complete(v).await,
        Err(e) => {
            warn!(
                error = %e,
                "Could not link the Mysa account from the pasted address (Link Mysa account action): {e}. The action reports the error; run it again to retry"
            );
            ctx.error(format!("Couldn't sign in: {e}")).await
        }
    }
}
