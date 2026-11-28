//! Sending mail through smtp.mail.me.com (STARTTLS on port 587).

use std::time::Duration;

use lettre::message::{Mailbox, Mailboxes, MultiPart, SinglePart, header::ContentType};
use lettre::transport::smtp::authentication::Credentials as SmtpCredentials;
use lettre::{AsyncSmtpTransport, AsyncTransport, Message, Tokio1Executor};

use crate::config::{Config, SMTP_HOST, SMTP_PORT};
use crate::error::{Error, Result};
use crate::util::no_line_breaks;

pub struct OutgoingEmail<'a> {
    pub to: &'a str,
    pub cc: Option<&'a str>,
    pub bcc: Option<&'a str>,
    pub subject: &'a str,
    pub body: &'a str,
    pub is_html: bool,
    pub in_reply_to: Option<&'a str>,
}

pub struct SentEmail {
    pub message_id: String,
    pub recipients: usize,
}

fn transport(cfg: &Config) -> Result<AsyncSmtpTransport<Tokio1Executor>> {
    let creds = cfg.credentials()?;
    Ok(AsyncSmtpTransport::<Tokio1Executor>::starttls_relay(SMTP_HOST)
        .map_err(|e| Error::Smtp(e.to_string()))?
        .port(SMTP_PORT)
        .credentials(SmtpCredentials::new(
            creds.username.clone(),
            creds.password.expose().to_string(),
        ))
        .timeout(Some(Duration::from_secs(30)))
        .build())
}

fn map_smtp(e: lettre::transport::smtp::Error) -> Error {
    let msg = e.to_string();
    let auth = e.status().is_some_and(|c| c.to_string().starts_with("535"))
        || msg.to_lowercase().contains("authentication");
    if auth {
        Error::Unauthorized(format!("SMTP: {msg}"))
    } else {
        Error::Smtp(msg)
    }
}

fn parse_recipients(field: &str, value: Option<&str>) -> Result<Vec<Mailbox>> {
    let Some(v) = value.map(str::trim).filter(|v| !v.is_empty()) else {
        return Ok(Vec::new());
    };
    no_line_breaks(field, v)?;
    let list: Mailboxes = v
        .parse()
        .map_err(|e| Error::invalid(format!("Invalid {field} address list {v:?}: {e}")))?;
    Ok(list.into_iter().collect())
}

pub async fn send(cfg: &Config, email: &OutgoingEmail<'_>) -> Result<SentEmail> {
    let from_addr = cfg.from_address.as_deref().ok_or_else(|| {
        Error::invalid(
            "No sender address: ICLOUD_EMAIL is not an email address, so set ICLOUD_FROM to \
             your @icloud.com (or custom-domain) address",
        )
    })?;
    let from = Mailbox::new(
        cfg.from_name.clone(),
        from_addr
            .parse()
            .map_err(|e| Error::invalid(format!("Invalid sender address {from_addr:?}: {e}")))?,
    );
    no_line_breaks("subject", email.subject)?;

    let to = parse_recipients("to", Some(email.to))?;
    if to.is_empty() {
        return Err(Error::invalid("At least one recipient is required in `to`"));
    }
    let cc = parse_recipients("cc", email.cc)?;
    let bcc = parse_recipients("bcc", email.bcc)?;
    let recipients = to.len() + cc.len() + bcc.len();

    let domain = from_addr.rsplit('@').next().unwrap_or("icloud.com");
    let message_id = format!("<{}@{domain}>", uuid::Uuid::new_v4());

    let mut builder = Message::builder()
        .from(from)
        .subject(email.subject)
        .message_id(Some(message_id.clone()));
    for m in to {
        builder = builder.to(m);
    }
    for m in cc {
        builder = builder.cc(m);
    }
    for m in bcc {
        builder = builder.bcc(m);
    }
    if let Some(id) = email.in_reply_to.map(str::trim).filter(|s| !s.is_empty()) {
        no_line_breaks("inReplyTo", id)?;
        let id = if id.starts_with('<') { id.to_string() } else { format!("<{id}>") };
        builder = builder.in_reply_to(id.clone()).references(id);
    }

    let message = if email.is_html {
        let plain = mail_parser::decoders::html::html_to_text(email.body);
        builder.multipart(MultiPart::alternative_plain_html(plain, email.body.to_string()))
    } else {
        builder.singlepart(
            SinglePart::builder()
                .header(ContentType::TEXT_PLAIN)
                .body(email.body.to_string()),
        )
    }
    .map_err(|e| Error::invalid(format!("Could not build message: {e}")))?;

    transport(cfg)?.send(message).await.map_err(map_smtp)?;
    Ok(SentEmail {
        message_id,
        recipients,
    })
}

/// Connect, STARTTLS and authenticate without sending anything.
pub async fn check(cfg: &Config) -> Result<()> {
    match transport(cfg)?.test_connection().await {
        Ok(true) => Ok(()),
        Ok(false) => Err(Error::Smtp("server did not accept the connection".into())),
        Err(e) => Err(map_smtp(e)),
    }
}
