//! Configuration, read once from the environment at startup.

use std::fmt;

use chrono_tz::Tz;

pub const IMAP_HOST: &str = "imap.mail.me.com";
pub const IMAP_PORT: u16 = 993;
pub const SMTP_HOST: &str = "smtp.mail.me.com";
pub const SMTP_PORT: u16 = 587;
pub const CALDAV_URL: &str = "https://caldav.icloud.com/";
pub const CARDDAV_URL: &str = "https://contacts.icloud.com/";

/// Largest page any list tool returns in one call.
pub const MAX_RESULTS: usize = 50;
/// Email bodies longer than this are truncated before being returned.
pub const EMAIL_BODY_MAX_CHARS: usize = 50_000;
/// Largest attachment (decoded) that get-attachment returns. The base64 in the
/// response is about a third larger.
pub const ATTACHMENT_MAX_BYTES: usize = 25 * 1024 * 1024;

/// A string that never shows up in `Debug` or `Display` output.
#[derive(Clone)]
pub struct Secret(String);

impl Secret {
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(****)")
    }
}

#[derive(Clone, Debug)]
pub struct Credentials {
    /// Login name for every protocol (usually the @icloud.com address).
    pub username: String,
    pub password: Secret,
}

#[derive(Clone, Debug)]
pub struct Config {
    pub credentials: Option<Credentials>,
    /// Address used in the From header of outgoing mail.
    pub from_address: Option<String>,
    /// Optional display name for outgoing mail.
    pub from_name: Option<String>,
    /// Zone used to interpret times without an offset and to display results.
    pub timezone: Tz,
}

impl Config {
    pub fn from_env() -> Self {
        let get = |key: &str| {
            std::env::var(key)
                .ok()
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
        };

        let credentials = match (get("ICLOUD_EMAIL"), get("ICLOUD_APP_PASSWORD")) {
            (Some(username), Some(password)) => Some(Credentials {
                username,
                password: Secret(password),
            }),
            _ => None,
        };

        let from_address = get("ICLOUD_FROM").or_else(|| {
            credentials
                .as_ref()
                .map(|c| c.username.clone())
                .filter(|u| u.contains('@'))
        });

        let timezone = get("ICLOUD_TIMEZONE")
            .and_then(|name| match name.parse::<Tz>() {
                Ok(tz) => Some(tz),
                Err(_) => {
                    tracing::warn!("ICLOUD_TIMEZONE={name} is not a known IANA zone, ignoring");
                    None
                }
            })
            .or_else(|| {
                iana_time_zone::get_timezone()
                    .ok()
                    .and_then(|name| name.parse::<Tz>().ok())
            })
            .unwrap_or(Tz::UTC);

        Config {
            credentials,
            from_address,
            from_name: get("ICLOUD_FROM_NAME"),
            timezone,
        }
    }

    pub fn credentials(&self) -> Result<&Credentials, crate::error::Error> {
        self.credentials
            .as_ref()
            .ok_or(crate::error::Error::NotConfigured)
    }
}
