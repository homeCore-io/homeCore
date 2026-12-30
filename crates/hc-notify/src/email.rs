//! SMTP email notification channel.
//!
//! Supports STARTTLS (port 587) and implicit TLS (port 465).
//! Credentials are PLAIN via username + password.

use anyhow::{Context, Result};
use async_trait::async_trait;
use lettre::{
    message::header::ContentType, transport::smtp::authentication::Credentials, AsyncSmtpTransport,
    AsyncTransport, Message, Tokio1Executor,
};
use serde::Deserialize;

use crate::channel::NotifyChannel;

/// TOML configuration for the email channel.
///
/// ```toml
/// [[notify.channels]]
/// name      = "alerts"
/// type      = "email"
/// smtp_host = "smtp.example.com"
/// smtp_port = 587          # optional, default 587
/// username  = "user@example.com"
/// password  = "secret"
/// from      = "homecore@example.com"
/// to        = ["ops@example.com", "admin@example.com"]
/// starttls  = true         # optional, default true; set false for port 465
/// ```
#[derive(Debug, Clone, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct EmailConfig {
    pub smtp_host: String,
    #[serde(default = "default_smtp_port")]
    pub smtp_port: u16,
    pub username: String,
    pub password: String,
    /// Envelope `From` address.
    pub from: String,
    /// One or more envelope `To` addresses.
    pub to: Vec<String>,
    /// `true`  → STARTTLS (port 587); `false` → implicit TLS (port 465).
    #[serde(default = "default_starttls")]
    pub starttls: bool,
}

fn default_smtp_port() -> u16 {
    587
}
fn default_starttls() -> bool {
    true
}

/// SMTP notification channel.
pub struct EmailChannel {
    transport: AsyncSmtpTransport<Tokio1Executor>,
    from: String,
    to: Vec<String>,
}

impl EmailChannel {
    pub fn new(cfg: &EmailConfig) -> Result<Self> {
        let creds = Credentials::new(cfg.username.clone(), cfg.password.clone());
        let builder = if cfg.starttls {
            AsyncSmtpTransport::<Tokio1Executor>::starttls_relay(&cfg.smtp_host)
                .context("SMTP STARTTLS relay setup failed")?
        } else {
            AsyncSmtpTransport::<Tokio1Executor>::relay(&cfg.smtp_host)
                .context("SMTP relay setup failed")?
        };
        let transport = builder.port(cfg.smtp_port).credentials(creds).build();
        Ok(Self {
            transport,
            from: cfg.from.clone(),
            to: cfg.to.clone(),
        })
    }
}

#[async_trait]
impl NotifyChannel for EmailChannel {
    async fn send_picture(
        &self,
        title: &str,
        message: &str,
        picture: &crate::Picture,
    ) -> Result<()> {
        use lettre::message::{Attachment, MultiPart, SinglePart};
        let kind = ContentType::parse(&picture.mime).context("Email: the picture's type")?;
        let mut failed = Vec::new();
        for recipient in &self.to {
            let sent: Result<()> = async {
                let email = Message::builder()
                    .from(self.from.parse().context("Invalid SMTP from address")?)
                    .to(recipient.parse().context("Invalid SMTP to address")?)
                    .subject(title)
                    .multipart(
                        MultiPart::mixed()
                            .singlepart(SinglePart::plain(message.to_string()))
                            .singlepart(
                                Attachment::new(picture.name.clone())
                                    .body(picture.bytes.clone(), kind.clone()),
                            ),
                    )
                    .context("Failed to build email message")?;
                self.transport
                    .send(email)
                    .await
                    .context("SMTP send failed")?;
                Ok(())
            }
            .await;
            if let Err(e) = sent {
                failed.push((recipient.clone(), e));
            }
        }
        outcome(self.to.len(), failed)
    }

    async fn send(&self, title: &str, message: &str) -> Result<()> {
        let mut failed = Vec::new();
        for recipient in &self.to {
            let sent: Result<()> = async {
                let email = Message::builder()
                    .from(self.from.parse().context("Invalid SMTP from address")?)
                    .to(recipient.parse().context("Invalid SMTP to address")?)
                    .subject(title)
                    .header(ContentType::TEXT_PLAIN)
                    .body(message.to_string())
                    .context("Failed to build email message")?;
                self.transport
                    .send(email)
                    .await
                    .context("SMTP send failed")?;
                Ok(())
            }
            .await;
            if let Err(e) = sent {
                failed.push((recipient.clone(), e));
            }
        }
        outcome(self.to.len(), failed)
    }
}

/// How a send to several people went. Everyone is tried: stopping at the
/// first address the server refused left everyone after it without the
/// message. Sent to some is sent (the rest are logged, each with why), so a
/// retry doesn't mail the ones who have it again; sent to none is the error.
fn outcome(recipients: usize, failed: Vec<(String, anyhow::Error)>) -> Result<()> {
    if failed.is_empty() {
        return Ok(());
    }
    if failed.len() == recipients {
        let (who, why) = &failed[0];
        anyhow::bail!("the email reached none of its {recipients} recipients; {who}: {why:#}");
    }
    for (who, why) in &failed {
        tracing::warn!(recipient = %who, error = %format!("{why:#}"), "An email was not sent to {who}: {why:#}. The other recipients have it; it is not sent to {who} again. Check the address in the channel's settings");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::outcome;

    #[test]
    fn one_refused_address_does_not_fail_the_rest() {
        assert!(outcome(2, vec![]).is_ok());
        assert!(outcome(2, vec![("a@x".into(), anyhow::anyhow!("refused"))]).is_ok());
        let none = outcome(1, vec![("a@x".into(), anyhow::anyhow!("refused"))]);
        assert!(none.unwrap_err().to_string().contains("a@x"));
    }
}
