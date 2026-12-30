//! Telegram Bot notification channel.
//!
//! Uses the Telegram Bot API `sendMessage` method.
//! Create a bot via @BotFather, get the token, then find your chat_id
//! by sending a message to the bot and calling `getUpdates`.
//!
//! ```toml
//! [[notify.channels]]
//! name      = "telegram"
//! type      = "telegram"
//! bot_token = "123456:ABC-DEF1234..."
//! chat_id   = "-100123456789"   # group/channel (negative) or user ID (positive)
//! markdown  = true              # optional — enable MarkdownV2 formatting
//! ```

use anyhow::{Context, Result};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::channel::NotifyChannel;

/// TOML configuration for the Telegram channel.
#[derive(Debug, Clone, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct TelegramConfig {
    pub bot_token: String,
    pub chat_id: String,
    /// When true, messages are sent with `parse_mode = "MarkdownV2"`.
    #[serde(default)]
    pub markdown: bool,
}

pub struct TelegramChannel {
    cfg: TelegramConfig,
    client: reqwest::Client,
    /// `https://api.telegram.org`; elsewhere only in tests.
    api: String,
}

impl TelegramChannel {
    pub fn new(cfg: TelegramConfig) -> Self {
        Self {
            cfg,
            client: crate::http_client(crate::HTTP_TIMEOUT),
            api: "https://api.telegram.org".into(),
        }
    }

    fn url(&self, method: &str) -> String {
        format!("{}/bot{}/{method}", self.api, self.cfg.bot_token)
    }
}

/// A failed request, without its URL: the bot token is in it, and the
/// error's whole chain reaches logs and `POST /notify/test`'s answer.
fn request_failed(e: reqwest::Error) -> anyhow::Error {
    anyhow::Error::new(e.without_url()).context("Telegram HTTP request failed")
}

#[derive(Serialize)]
struct SendMessage<'a> {
    chat_id: &'a str,
    text: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    parse_mode: Option<&'static str>,
}

/// A photo's caption: Telegram takes up to 1024 characters.
pub fn caption(title: &str, message: &str) -> String {
    let text = if title.is_empty() {
        message.to_string()
    } else {
        format!("{title}\n{message}")
    };
    if text.chars().count() <= 1024 {
        return text;
    }
    let mut out: String = text.chars().take(1023).collect();
    out.push('…');
    out
}

#[async_trait]
impl NotifyChannel for TelegramChannel {
    async fn send_picture(
        &self,
        title: &str,
        message: &str,
        picture: &crate::Picture,
    ) -> Result<()> {
        let url = self.url("sendPhoto");
        // See `send` for why a refused markdown message goes again as plain.
        let mut markdown = self.cfg.markdown;
        loop {
            let photo = reqwest::multipart::Part::bytes(picture.bytes.clone())
                .file_name(picture.name.clone())
                .mime_str(&picture.mime)
                .context("Telegram: the picture's type")?;
            let mut form = reqwest::multipart::Form::new()
                .text("chat_id", self.cfg.chat_id.clone())
                .text("caption", caption(title, message))
                .part("photo", photo);
            if markdown {
                form = form.text("parse_mode", "MarkdownV2");
            }
            let resp = self
                .client
                .post(&url)
                .multipart(form)
                .send()
                .await
                .map_err(request_failed)?;
            if resp.status().is_success() {
                return Ok(());
            }
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            if markdown && not_markdown(status.as_u16(), &body) {
                tracing::warn!(chat = %self.cfg.chat_id, "Telegram refused a picture's caption as MarkdownV2 ({body}); sending it again as plain text. Turn markdown off for this channel, or escape the characters MarkdownV2 reserves in your own messages");
                markdown = false;
                continue;
            }
            anyhow::bail!("Telegram API returned {status}: {body}");
        }
    }

    async fn send(&self, title: &str, message: &str) -> Result<()> {
        let text = if title.is_empty() {
            message.to_string()
        } else {
            format!("{title}\n{message}")
        };

        let url = self.url("sendMessage");

        // With markdown on, the text is sent as MarkdownV2, where a full
        // stop, a dash or a bracket not escaped is an error: Telegram
        // refused nearly every alert ("Garage Door open after 22:00.") and
        // nothing arrived. A message it can't read as markdown goes again
        // as plain text, so the words get there either way.
        let mut markdown = self.cfg.markdown;
        loop {
            let body = SendMessage {
                chat_id: &self.cfg.chat_id,
                text: &text,
                parse_mode: markdown.then_some("MarkdownV2"),
            };
            let resp = self
                .client
                .post(&url)
                .json(&body)
                .send()
                .await
                .map_err(request_failed)?;
            if resp.status().is_success() {
                return Ok(());
            }
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            if markdown && not_markdown(status.as_u16(), &body) {
                tracing::warn!(chat = %self.cfg.chat_id, "Telegram refused a message as MarkdownV2 ({body}); sending it again as plain text. Turn markdown off for this channel, or escape the characters MarkdownV2 reserves in your own messages");
                markdown = false;
                continue;
            }
            anyhow::bail!("Telegram API returned {status}: {body}");
        }
    }
}

/// Whether Telegram's answer says the text is not valid markdown.
fn not_markdown(status: u16, body: &str) -> bool {
    status == 400 && body.contains("can't parse entities")
}

#[cfg(test)]
mod caption_tests {
    use super::caption;

    #[test]
    fn a_markdown_refusal_is_told_from_other_errors() {
        let refused = r#"{"ok":false,"error_code":400,"description":"Bad Request: can't parse entities: Character '.' is reserved and must be escaped with the preceding '\\'"}"#;
        assert!(super::not_markdown(400, refused));
        assert!(!super::not_markdown(
            400,
            r#"{"description":"Bad Request: chat not found"}"#
        ));
        assert!(!super::not_markdown(429, refused));
    }

    #[test]
    fn a_caption_fits_telegrams_limit() {
        assert_eq!(caption("Front Deck", "a person"), "Front Deck\na person");
        assert_eq!(caption("", "a person"), "a person");
        let long = caption("t", &"x".repeat(2000));
        assert_eq!(long.chars().count(), 1024);
        assert!(long.ends_with('…'));
    }
}

#[cfg(test)]
mod request_tests {
    use super::*;
    use std::time::Duration;

    fn channel(api: String, timeout: Duration) -> TelegramChannel {
        TelegramChannel {
            cfg: TelegramConfig {
                bot_token: "123456:SECRET-TOKEN".into(),
                chat_id: "42".into(),
                markdown: false,
            },
            client: crate::http_client(timeout),
            api,
        }
    }

    /// A failed request's error, chain and all, never carries the bot token:
    /// the chain is what `POST /notify/test` answers with.
    #[tokio::test]
    async fn a_failed_request_does_not_say_the_token() {
        let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = closed.local_addr().unwrap();
        drop(closed);
        let err = channel(format!("http://{addr}"), Duration::from_secs(5))
            .send("t", "m")
            .await
            .unwrap_err();
        let said = format!("{err:#} {err:?}");
        assert!(!said.contains("SECRET-TOKEN"), "{said}");
        assert!(said.contains("Telegram HTTP request failed"), "{said}");
    }

    /// A service that takes the connection and never answers is given up on.
    #[tokio::test]
    async fn a_service_that_never_answers_times_out() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((s, _)) = listener.accept().await {
                held.push(s);
            }
        });
        // Built first: loading the TLS roots is slow on a busy machine.
        let ch = channel(format!("http://{addr}"), Duration::from_millis(500));
        // Without a timeout the request never ends; the margin is for load.
        let r = tokio::time::timeout(Duration::from_secs(30), ch.send("t", "m"))
            .await
            .expect("the request must time out by itself");
        assert!(r.is_err());
    }
}
