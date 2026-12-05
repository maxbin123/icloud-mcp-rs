//! Error type shared by every protocol client.
//!
//! Tool handlers turn these into `isError: true` results with a message the
//! model can act on, rather than into JSON-RPC protocol errors.

use thiserror::Error;

#[derive(Debug, Error)]
pub enum Error {
    #[error(
        "iCloud credentials are not configured. Set ICLOUD_EMAIL and ICLOUD_APP_PASSWORD \
         (an app-specific password from account.apple.com → Sign-In and Security → \
         App-Specific Passwords)."
    )]
    NotConfigured,

    #[error(
        "Authentication failed ({0}). Check ICLOUD_EMAIL and ICLOUD_APP_PASSWORD: the password \
         must be an app-specific password, not your Apple ID password."
    )]
    Unauthorized(String),

    #[error("{0}")]
    InvalidInput(String),

    #[error("Not found: {0}")]
    NotFound(String),

    #[error(
        "The item changed on the server since it was read ({0}). Read it again and retry."
    )]
    Conflict(String),

    #[error("Too large: {0}")]
    TooLarge(String),

    #[error("IMAP error: {0}")]
    Imap(String),

    #[error("SMTP error: {0}")]
    Smtp(String),

    #[error("CalDAV/CardDAV error: {0}")]
    Dav(String),

    #[error("Network error: {0}")]
    Network(String),
}

pub type Result<T, E = Error> = std::result::Result<T, E>;

impl Error {
    pub fn invalid(msg: impl Into<String>) -> Self {
        Error::InvalidInput(msg.into())
    }
}

impl From<reqwest::Error> for Error {
    fn from(e: reqwest::Error) -> Self {
        // reqwest's Display omits the cause chain, which is where the useful
        // part (DNS failure, TLS error, timeout) lives.
        let mut msg = e.to_string();
        let mut source = std::error::Error::source(&e);
        while let Some(s) = source {
            msg.push_str(": ");
            msg.push_str(&s.to_string());
            source = s.source();
        }
        Error::Network(msg)
    }
}
