//! iCloud Mail over IMAP (reading) and SMTP (sending).

pub mod mime;
pub mod smtp;

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_imap::imap_proto::{MessageSection, SectionPath};
use async_imap::types::{Fetch, Flag, NameAttribute};
use chrono::{DateTime, NaiveDate, Utc};
use futures::TryStreamExt;
use mail_parser::{Address, MessageParser, MimeHeaders};
use schemars::JsonSchema;
use serde::Serialize;
use tokio::net::TcpStream;
use tokio::sync::Mutex;
use tokio_rustls::TlsConnector;
use tokio_rustls::rustls::pki_types::ServerName;

use crate::config::{ATTACHMENT_MAX_BYTES, Config, EMAIL_BODY_MAX_CHARS, IMAP_HOST, IMAP_PORT};
use crate::error::{Error, Result};
use crate::util::{iso, mutf7_decode, truncate_chars};

type TlsStream = tokio_rustls::client::TlsStream<TcpStream>;
type Session = async_imap::Session<TlsStream>;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
const OP_TIMEOUT: Duration = Duration::from_secs(90);
/// A pooled connection idle longer than this is replaced rather than reused.
const MAX_IDLE: Duration = Duration::from_secs(240);
const SUMMARY_QUERY: &str = "(UID FLAGS INTERNALDATE RFC822.SIZE BODY.PEEK[HEADER])";

#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct Folder {
    /// Name to pass as `folder`.
    pub name: String,
    /// Special-use role (inbox, sent, drafts, trash, junk, archive), if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    pub selectable: bool,
    #[serde(skip)]
    wire_name: String,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct EmailSummary {
    /// IMAP UID: pass as `uid` to read-email / mark-as-read, with the same folder.
    pub uid: u32,
    pub folder: String,
    pub subject: String,
    pub from: String,
    pub to: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub date: Option<String>,
    pub unread: bool,
    pub flagged: bool,
    pub answered: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size: Option<u32>,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct Attachment {
    /// Position to pass as `index` to get-attachment (0-based). Absent in the
    /// rare case the server's view of the MIME structure differs from ours;
    /// use `part` or `filename` then.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub index: Option<usize>,
    /// IMAP MIME part number (e.g. "2" or "1.3"); get-attachment also accepts it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub part: Option<String>,
    pub filename: String,
    pub content_type: String,
    /// Decoded size in bytes.
    pub size: usize,
}

/// Which attachment get-attachment should return.
#[derive(Debug, Clone)]
pub enum AttachmentSelector {
    /// Position in read-email's attachment list (0-based).
    Index(usize),
    Filename(String),
    /// IMAP part number such as "2" or "1.3".
    Part(String),
}

/// One downloaded attachment.
#[derive(Debug, Clone)]
pub struct AttachmentData {
    pub uid: u32,
    pub folder: String,
    pub index: Option<usize>,
    pub part: String,
    pub filename: String,
    pub content_type: String,
    /// Content-Transfer-Encoding the part had on the server.
    pub transfer_encoding: &'static str,
    /// Decoded bytes.
    pub data: Vec<u8>,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct EmailDetail {
    pub uid: u32,
    pub folder: String,
    pub subject: String,
    pub from: String,
    pub to: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub cc: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub reply_to: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub date: Option<String>,
    /// Message-ID header; pass as `inReplyTo` to send-email to reply in-thread.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message_id: Option<String>,
    pub unread: bool,
    pub body: String,
    pub body_truncated: bool,
    pub attachments: Vec<Attachment>,
}

#[derive(Debug, Default)]
pub struct SearchCriteria {
    pub text: Option<String>,
    pub from: Option<String>,
    pub to: Option<String>,
    pub subject: Option<String>,
    pub unread_only: bool,
    pub since: Option<NaiveDate>,
    pub before: Option<NaiveDate>,
}

struct Conn {
    session: Session,
    last_used: Instant,
    folders: Option<Vec<Folder>>,
}

pub struct Imap {
    cfg: Arc<Config>,
    tls: TlsConnector,
    conn: Mutex<Option<Conn>>,
}

/// async-imap formats NO/BAD responses as `code: None, info: Some("...")`;
/// keep just the server's text.
fn server_text(msg: &str) -> String {
    msg.split_once("info: Some(\"")
        .and_then(|(_, rest)| rest.rsplit_once("\")"))
        .map(|(info, _)| info.replace("\\\"", "\""))
        .unwrap_or_else(|| msg.to_string())
}

fn map_imap(e: async_imap::error::Error) -> Error {
    use async_imap::error::Error as E;
    match e {
        E::Io(io) => Error::Network(format!("IMAP connection: {io}")),
        E::ConnectionLost => Error::Network("IMAP connection lost".into()),
        E::No(msg) | E::Bad(msg) => {
            let msg = server_text(&msg);
            let lower = msg.to_lowercase();
            if lower.contains("nonexistent") || lower.contains("not exist") || lower.contains("unknown mailbox") {
                Error::NotFound(format!("mailbox ({msg})"))
            } else {
                Error::Imap(msg)
            }
        }
        other => Error::Imap(other.to_string()),
    }
}

/// Run `$body` (an expression producing a future over `$conn: &mut Conn`)
/// on the pooled connection, reconnecting once if a reused connection has
/// gone stale. Every operation here is idempotent, so a retry is safe.
macro_rules! with_conn {
    ($self:ident, |$conn:ident| $body:expr) => {{
        let mut guard = $self.conn.lock().await;
        let mut retried = false;
        loop {
            let stale = guard.as_ref().is_none_or(|c| c.last_used.elapsed() > MAX_IDLE);
            if stale {
                if let Some(mut old) = guard.take() {
                    let _ = tokio::time::timeout(Duration::from_secs(3), old.session.logout()).await;
                }
                *guard = Some($self.connect().await?);
            }
            let $conn = guard.as_mut().expect("connection present");
            let result = match tokio::time::timeout(OP_TIMEOUT, $body).await {
                Ok(r) => r,
                Err(_) => Err(Error::Network("IMAP operation timed out".into())),
            };
            match result {
                Ok(v) => {
                    if let Some(c) = guard.as_mut() {
                        c.last_used = Instant::now();
                    }
                    break Ok(v);
                }
                Err(Error::Network(msg)) => {
                    *guard = None;
                    if stale || retried {
                        break Err(Error::Network(msg));
                    }
                    tracing::debug!("IMAP connection dropped ({msg}); reconnecting");
                    retried = true;
                }
                Err(e) => break Err(e),
            }
        }
    }};
}

impl Imap {
    pub fn new(cfg: Arc<Config>) -> Self {
        let roots = rustls::RootCertStore {
            roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
        };
        let tls_cfg = rustls::ClientConfig::builder()
            .with_root_certificates(roots)
            .with_no_client_auth();
        Self {
            cfg,
            tls: TlsConnector::from(Arc::new(tls_cfg)),
            conn: Mutex::new(None),
        }
    }

    async fn connect(&self) -> Result<Conn> {
        let creds = self.cfg.credentials()?;
        let timed = |what: &'static str| move |_| Error::Network(format!("IMAP {what} timed out"));

        let tcp = tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect((IMAP_HOST, IMAP_PORT)))
            .await
            .map_err(timed("connect"))?
            .map_err(|e| Error::Network(format!("IMAP connect to {IMAP_HOST}: {e}")))?;
        let name = ServerName::try_from(IMAP_HOST).expect("valid host name");
        let tls = tokio::time::timeout(CONNECT_TIMEOUT, self.tls.connect(name, tcp))
            .await
            .map_err(timed("TLS handshake"))?
            .map_err(|e| Error::Network(format!("IMAP TLS: {e}")))?;

        let mut client = async_imap::Client::new(tls);
        tokio::time::timeout(CONNECT_TIMEOUT, client.read_response())
            .await
            .map_err(timed("greeting"))?
            .map_err(|e| Error::Network(format!("IMAP greeting: {e}")))?
            .ok_or_else(|| Error::Network("IMAP server closed the connection".into()))?;

        let session = tokio::time::timeout(
            CONNECT_TIMEOUT,
            client.login(&creds.username, creds.password.expose()),
        )
        .await
        .map_err(timed("login"))?
        .map_err(|(e, _)| match e {
            async_imap::error::Error::No(msg) | async_imap::error::Error::Bad(msg) => {
                Error::Unauthorized(format!("IMAP: {}", server_text(&msg)))
            }
            other => map_imap(other),
        })?;

        Ok(Conn {
            session,
            last_used: Instant::now(),
            folders: None,
        })
    }

    pub async fn check(&self) -> Result<String> {
        let folders = with_conn!(self, |c| Self::folders(c)).map(|f| f.len())?;
        Ok(format!("{folders} folders"))
    }

    pub async fn list_folders(&self) -> Result<Vec<Folder>> {
        with_conn!(self, |c| Self::folders(c))
    }

    pub async fn list_emails(&self, folder: &str, count: usize) -> Result<Vec<EmailSummary>> {
        let tz = self.cfg.timezone;
        with_conn!(self, |c| Self::op_list(c, folder, count, tz))
    }

    pub async fn search(
        &self,
        folder: &str,
        criteria: &SearchCriteria,
        count: usize,
    ) -> Result<Vec<EmailSummary>> {
        let query = build_search_query(criteria)?;
        let tz = self.cfg.timezone;
        with_conn!(self, |c| Self::op_search(c, folder, &query, count, tz))
    }

    pub async fn read(&self, folder: &str, uid: u32) -> Result<EmailDetail> {
        let tz = self.cfg.timezone;
        with_conn!(self, |c| Self::op_read(c, folder, uid, tz))
    }

    /// Download one attachment without touching its flags: the folder is
    /// opened with EXAMINE (read-only) and every fetch uses BODY.PEEK.
    pub async fn get_attachment(
        &self,
        folder: &str,
        uid: u32,
        selector: &AttachmentSelector,
    ) -> Result<AttachmentData> {
        with_conn!(self, |c| Self::op_get_attachment(c, folder, uid, selector, ATTACHMENT_MAX_BYTES))
    }

    pub async fn set_seen(&self, folder: &str, uid: u32, seen: bool) -> Result<()> {
        with_conn!(self, |c| Self::op_set_seen(c, folder, uid, seen))
    }

    // -- operations on a live connection ------------------------------------

    async fn folders(c: &mut Conn) -> Result<Vec<Folder>> {
        if let Some(f) = &c.folders {
            return Ok(f.clone());
        }
        let names: Vec<_> = c
            .session
            .list(Some(""), Some("*"))
            .await
            .map_err(map_imap)?
            .try_collect()
            .await
            .map_err(map_imap)?;
        let mut folders: Vec<Folder> = names
            .iter()
            .map(|n| {
                let attrs = n.attributes();
                let role = if n.name().eq_ignore_ascii_case("INBOX") {
                    Some("inbox")
                } else {
                    attrs.iter().find_map(|a| match a {
                        NameAttribute::Sent => Some("sent"),
                        NameAttribute::Drafts => Some("drafts"),
                        NameAttribute::Trash => Some("trash"),
                        NameAttribute::Junk => Some("junk"),
                        NameAttribute::Archive => Some("archive"),
                        _ => None,
                    })
                };
                Folder {
                    name: mutf7_decode(n.name()),
                    role: role.map(str::to_string),
                    selectable: !attrs.iter().any(|a| matches!(a, NameAttribute::NoSelect)),
                    wire_name: n.name().to_string(),
                }
            })
            .collect();
        folders.sort_by(|a, b| {
            (a.role.is_none(), a.name.to_lowercase()).cmp(&(b.role.is_none(), b.name.to_lowercase()))
        });
        c.folders = Some(folders.clone());
        Ok(folders)
    }

    /// Map a user-facing folder (an alias like "sent" or a name from
    /// list-folders) to (display name, wire name).
    async fn resolve_folder(c: &mut Conn, folder: &str) -> Result<(String, String)> {
        let folder = folder.trim();
        if folder.is_empty() || folder.eq_ignore_ascii_case("inbox") {
            return Ok(("INBOX".into(), "INBOX".into()));
        }
        let lower = folder.to_lowercase();
        let role = match lower.as_str() {
            "sent" | "sent messages" | "sent items" => Some("sent"),
            "drafts" | "draft" => Some("drafts"),
            "trash" | "deleted" | "deleted messages" | "bin" => Some("trash"),
            "junk" | "spam" => Some("junk"),
            "archive" | "archived" => Some("archive"),
            _ => None,
        };
        let folders = Self::folders(c).await?;
        if let Some(f) = folders.iter().find(|f| f.name == folder) {
            return Ok((f.name.clone(), f.wire_name.clone()));
        }
        if let Some(role) = role {
            if let Some(f) = folders.iter().find(|f| f.role.as_deref() == Some(role)) {
                return Ok((f.name.clone(), f.wire_name.clone()));
            }
        }
        if let Some(f) = folders.iter().find(|f| f.name.to_lowercase() == lower) {
            return Ok((f.name.clone(), f.wire_name.clone()));
        }
        Err(Error::NotFound(format!(
            "folder {folder:?}. Available: {}",
            folders
                .iter()
                .filter(|f| f.selectable)
                .map(|f| f.name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        )))
    }

    async fn op_list(c: &mut Conn, folder: &str, count: usize, tz: chrono_tz::Tz) -> Result<Vec<EmailSummary>> {
        let (display, wire) = Self::resolve_folder(c, folder).await?;
        let mbox = c.session.examine(&wire).await.map_err(map_imap)?;
        if mbox.exists == 0 || count == 0 {
            return Ok(Vec::new());
        }
        let first = mbox.exists.saturating_sub(count as u32 - 1).max(1);
        let fetches: Vec<Fetch> = c
            .session
            .fetch(format!("{first}:{}", mbox.exists), SUMMARY_QUERY)
            .await
            .map_err(map_imap)?
            .try_collect()
            .await
            .map_err(map_imap)?;
        Ok(summaries(&fetches, &display, tz))
    }

    async fn op_search(
        c: &mut Conn,
        folder: &str,
        query: &str,
        count: usize,
        tz: chrono_tz::Tz,
    ) -> Result<Vec<EmailSummary>> {
        let (display, wire) = Self::resolve_folder(c, folder).await?;
        c.session.examine(&wire).await.map_err(map_imap)?;
        let mut uids: Vec<u32> = c
            .session
            .uid_search(query)
            .await
            .map_err(map_imap)?
            .into_iter()
            .collect();
        if uids.is_empty() || count == 0 {
            return Ok(Vec::new());
        }
        uids.sort_unstable();
        let newest = &uids[uids.len().saturating_sub(count)..];
        let set = newest.iter().map(u32::to_string).collect::<Vec<_>>().join(",");
        let fetches: Vec<Fetch> = c
            .session
            .uid_fetch(set, SUMMARY_QUERY)
            .await
            .map_err(map_imap)?
            .try_collect()
            .await
            .map_err(map_imap)?;
        Ok(summaries(&fetches, &display, tz))
    }

    async fn op_read(c: &mut Conn, folder: &str, uid: u32, tz: chrono_tz::Tz) -> Result<EmailDetail> {
        let (display, wire) = Self::resolve_folder(c, folder).await?;
        c.session.examine(&wire).await.map_err(map_imap)?;
        let fetches: Vec<Fetch> = c
            .session
            .uid_fetch(uid.to_string(), "(UID FLAGS INTERNALDATE BODYSTRUCTURE BODY.PEEK[])")
            .await
            .map_err(map_imap)?
            .try_collect()
            .await
            .map_err(map_imap)?;
        let f = fetches
            .iter()
            .find(|f| f.uid == Some(uid))
            .ok_or_else(|| Error::NotFound(format!("message UID {uid} in {display}")))?;
        let raw = f
            .body()
            .ok_or_else(|| Error::Imap(format!("server returned no body for UID {uid}")))?;
        let msg = MessageParser::default()
            .parse(raw)
            .ok_or_else(|| Error::Imap(format!("could not parse message UID {uid}")))?;

        let body = msg
            .body_text(0)
            .map(|b| b.into_owned())
            .or_else(|| msg.body_html(0).map(|h| mail_parser::decoders::html::html_to_text(&h)))
            .unwrap_or_default();
        let (body, body_truncated) = truncate_chars(body.trim(), EMAIL_BODY_MAX_CHARS);

        // Number attachments from BODYSTRUCTURE, exactly as get-attachment does.
        let leaves = f.bodystructure().map(mime::leaves).unwrap_or_default();
        let index_of: HashMap<&str, usize> = leaves
            .iter()
            .filter(|l| l.is_attachment)
            .enumerate()
            .map(|(i, l)| (l.part.as_str(), i))
            .collect();
        let part_numbers = mime::part_numbers(&msg);
        let attachments = msg
            .attachments
            .iter()
            .filter_map(|id| Some((part_numbers.get(id), msg.part(*id)?)))
            .map(|(part, a)| Attachment {
                index: part.and_then(|p| index_of.get(p.as_str()).copied()),
                part: part.cloned(),
                filename: a
                    .attachment_name()
                    .map(str::to_string)
                    .unwrap_or_else(|| UNNAMED.into()),
                content_type: mime_type_of(a).unwrap_or_else(|| "application/octet-stream".into()),
                size: a.len(),
            })
            .collect();

        let date = msg
            .date()
            .and_then(|d| DateTime::<Utc>::from_timestamp(d.to_timestamp(), 0))
            .or_else(|| f.internal_date().map(|d| d.with_timezone(&Utc)))
            .map(|d| iso(d, tz));

        Ok(EmailDetail {
            uid,
            folder: display,
            subject: msg.subject().unwrap_or("(No subject)").to_string(),
            from: fmt_addresses(msg.from()),
            to: fmt_addresses(msg.to()),
            cc: fmt_addresses(msg.cc()),
            reply_to: fmt_addresses(msg.reply_to()),
            date,
            message_id: msg.message_id().map(|id| format!("<{id}>")),
            unread: !f.flags().any(|fl| matches!(fl, Flag::Seen)),
            body,
            body_truncated,
            attachments,
        })
    }

    async fn op_get_attachment(
        c: &mut Conn,
        folder: &str,
        uid: u32,
        selector: &AttachmentSelector,
        max_bytes: usize,
    ) -> Result<AttachmentData> {
        let (display, wire) = Self::resolve_folder(c, folder).await?;
        // EXAMINE opens the folder read-only, so nothing below can set \Seen.
        c.session.examine(&wire).await.map_err(map_imap)?;

        // 1. The MIME structure only; no content is downloaded yet.
        let fetches: Vec<Fetch> = c
            .session
            .uid_fetch(uid.to_string(), "(UID BODYSTRUCTURE)")
            .await
            .map_err(map_imap)?
            .try_collect()
            .await
            .map_err(map_imap)?;
        let f = fetches
            .iter()
            .find(|f| f.uid == Some(uid))
            .ok_or_else(|| Error::NotFound(format!("message UID {uid} in {display}")))?;
        let bs = f
            .bodystructure()
            .ok_or_else(|| Error::Imap(format!("server returned no BODYSTRUCTURE for UID {uid}")))?;
        let single_part = !matches!(bs, async_imap::imap_proto::BodyStructure::Multipart { .. });
        let leaves = mime::leaves(bs);
        let attachments: Vec<&mime::Leaf> = leaves.iter().filter(|l| l.is_attachment).collect();

        let candidates: Vec<&mime::Leaf> = match selector {
            AttachmentSelector::Index(i) => {
                if attachments.is_empty() {
                    return Err(Error::NotFound(format!(
                        "message UID {uid} in {display} has no attachments"
                    )));
                }
                let leaf = attachments.get(*i).ok_or_else(|| {
                    Error::invalid(format!(
                        "index {i} is out of range: message UID {uid} has {} attachment(s), indexes 0–{}",
                        attachments.len(),
                        attachments.len() - 1
                    ))
                })?;
                vec![*leaf]
            }
            AttachmentSelector::Filename(_) => {
                if attachments.is_empty() {
                    return Err(Error::NotFound(format!(
                        "message UID {uid} in {display} has no attachments"
                    )));
                }
                attachments.clone()
            }
            AttachmentSelector::Part(p) => {
                let want = mime::parse_part(p)
                    .ok_or_else(|| Error::invalid(format!("part must look like \"2\" or \"1.3\", got {p:?}")))?;
                let want = want.iter().map(u32::to_string).collect::<Vec<_>>().join(".");
                let leaf = leaves.iter().find(|l| l.part == want).ok_or_else(|| {
                    Error::NotFound(format!(
                        "part {want} in message UID {uid} (leaf parts: {})",
                        leaves.iter().map(|l| l.part.as_str()).collect::<Vec<_>>().join(", ")
                    ))
                })?;
                vec![leaf]
            }
        };

        // 2. MIME headers of the candidates, so names match read-email exactly.
        let named = Self::fetch_part_names(c, uid, &candidates, single_part).await?;
        let chosen = match selector {
            AttachmentSelector::Filename(want) => pick_by_name(want, &named, uid)?,
            _ => 0,
        };
        let leaf = candidates[chosen];
        let (filename, content_type) = named[chosen].clone();
        let too_large = |size: usize| {
            Error::TooLarge(format!(
                "attachment {filename:?} is {} ({size} bytes); get-attachment returns at most {} ({max_bytes} bytes)",
                human_size(size),
                human_size(max_bytes)
            ))
        };
        let estimate = leaf.encoding.min_decoded_size(leaf.octets);
        if estimate > max_bytes {
            return Err(too_large(estimate));
        }

        // 3. The part itself.
        let path = SectionPath::Part(mime::parse_part(&leaf.part).unwrap_or_default(), None);
        let fetches: Vec<Fetch> = c
            .session
            .uid_fetch(uid.to_string(), format!("(UID BODY.PEEK[{}])", leaf.part))
            .await
            .map_err(map_imap)?
            .try_collect()
            .await
            .map_err(map_imap)?;
        let raw = fetches
            .iter()
            .find(|f| f.uid == Some(uid))
            .and_then(|f| f.section(&path))
            .ok_or_else(|| Error::Imap(format!("server returned no data for part {} of UID {uid}", leaf.part)))?;
        let data = mime::decode(leaf.encoding, raw);
        if data.len() > max_bytes {
            return Err(too_large(data.len()));
        }

        Ok(AttachmentData {
            uid,
            folder: display,
            index: attachments.iter().position(|a| a.part == leaf.part),
            part: leaf.part.clone(),
            filename,
            content_type,
            transfer_encoding: leaf.encoding.as_str(),
            data,
        })
    }

    /// (filename, content type) of each part, read from its MIME header with
    /// the same parser and fallbacks as read-email.
    async fn fetch_part_names(
        c: &mut Conn,
        uid: u32,
        parts: &[&mime::Leaf],
        single_part: bool,
    ) -> Result<Vec<(String, String)>> {
        // A single-part message's MIME header is the message header.
        let section = |leaf: &mime::Leaf| -> (String, SectionPath) {
            if single_part {
                ("HEADER".into(), SectionPath::Full(MessageSection::Header))
            } else {
                (
                    format!("{}.MIME", leaf.part),
                    SectionPath::Part(mime::parse_part(&leaf.part).unwrap_or_default(), Some(MessageSection::Mime)),
                )
            }
        };
        let mut items: Vec<String> = parts.iter().map(|l| format!("BODY.PEEK[{}]", section(l).0)).collect();
        items.dedup();
        let fetches: Vec<Fetch> = c
            .session
            .uid_fetch(uid.to_string(), format!("(UID {})", items.join(" ")))
            .await
            .map_err(map_imap)?
            .try_collect()
            .await
            .map_err(map_imap)?;
        let f = fetches.iter().find(|f| f.uid == Some(uid));
        let parser = MessageParser::default();
        Ok(parts
            .iter()
            .map(|leaf| {
                let header = f
                    .and_then(|f| f.section(&section(leaf).1))
                    .and_then(|h| parser.parse_headers(h));
                let part = header.as_ref().and_then(|m| m.parts.first());
                (
                    part.and_then(|p| p.attachment_name())
                        .map(str::to_string)
                        .unwrap_or_else(|| UNNAMED.into()),
                    part.and_then(mime_type_of).unwrap_or_else(|| leaf.mime_type.clone()),
                )
            })
            .collect())
    }

    async fn op_set_seen(c: &mut Conn, folder: &str, uid: u32, seen: bool) -> Result<()> {
        let (display, wire) = Self::resolve_folder(c, folder).await?;
        c.session.select(&wire).await.map_err(map_imap)?;
        let op = if seen { "+FLAGS.SILENT (\\Seen)" } else { "-FLAGS.SILENT (\\Seen)" };
        let _: Vec<Fetch> = c
            .session
            .uid_store(uid.to_string(), op)
            .await
            .map_err(map_imap)?
            .try_collect()
            .await
            .map_err(map_imap)?;
        // STORE on a missing UID succeeds silently, so confirm it exists.
        let found = c
            .session
            .uid_search(format!("UID {uid}"))
            .await
            .map_err(map_imap)?;
        if found.is_empty() {
            return Err(Error::NotFound(format!("message UID {uid} in {display}")));
        }
        Ok(())
    }
}

const UNNAMED: &str = "(unnamed)";

fn mime_type_of<'x>(h: &impl MimeHeaders<'x>) -> Option<String> {
    h.content_type().map(|ct| match ct.subtype() {
        Some(sub) => format!("{}/{}", ct.ctype(), sub),
        None => ct.ctype().to_string(),
    })
}

/// Pick an attachment by file name: an exact match first, then one that
/// differs only in case or surrounding spaces.
fn pick_by_name(want: &str, named: &[(String, String)], uid: u32) -> Result<usize> {
    let exact: Vec<usize> = (0..named.len()).filter(|&i| named[i].0 == want).collect();
    let found = if exact.is_empty() {
        let want = want.trim().to_lowercase();
        (0..named.len())
            .filter(|&i| named[i].0.trim().to_lowercase() == want)
            .collect()
    } else {
        exact
    };
    match found.as_slice() {
        [i] => Ok(*i),
        [] => Err(Error::NotFound(format!(
            "attachment named {want:?} in message UID {uid}. Attachments: {}",
            named
                .iter()
                .enumerate()
                .map(|(i, (n, _))| format!("[{i}] {n}"))
                .collect::<Vec<_>>()
                .join(", ")
        ))),
        many => Err(Error::invalid(format!(
            "{} attachments are named {want:?} (indexes {}); pass index instead",
            many.len(),
            many.iter().map(usize::to_string).collect::<Vec<_>>().join(", ")
        ))),
    }
}

fn human_size(bytes: usize) -> String {
    if bytes >= 1024 * 1024 {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    } else {
        format!("{} KB", bytes.div_ceil(1024))
    }
}

fn fmt_addresses(addr: Option<&Address>) -> String {
    let Some(addr) = addr else { return String::new() };
    addr.iter()
        .map(|a| match (a.name(), a.address()) {
            (Some(n), Some(e)) if !n.is_empty() => format!("{n} <{e}>"),
            (_, Some(e)) => e.to_string(),
            (Some(n), None) => n.to_string(),
            (None, None) => String::new(),
        })
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(", ")
}

fn summaries(fetches: &[Fetch], folder: &str, tz: chrono_tz::Tz) -> Vec<EmailSummary> {
    let parser = MessageParser::default();
    let mut out: Vec<(DateTime<Utc>, EmailSummary)> = fetches
        .iter()
        .filter_map(|f| {
            let uid = f.uid?;
            let header = f.header().and_then(|h| parser.parse(h));
            let internal = f.internal_date().map(|d| d.with_timezone(&Utc));
            let date = header
                .as_ref()
                .and_then(|m| m.date())
                .and_then(|d| DateTime::<Utc>::from_timestamp(d.to_timestamp(), 0))
                .or(internal);
            let flags: Vec<Flag> = f.flags().collect();
            let summary = EmailSummary {
                uid,
                folder: folder.to_string(),
                subject: header
                    .as_ref()
                    .and_then(|m| m.subject())
                    .unwrap_or("(No subject)")
                    .to_string(),
                from: fmt_addresses(header.as_ref().and_then(|m| m.from())),
                to: fmt_addresses(header.as_ref().and_then(|m| m.to())),
                date: date.map(|d| iso(d, tz)),
                unread: !flags.iter().any(|fl| matches!(fl, Flag::Seen)),
                flagged: flags.iter().any(|fl| matches!(fl, Flag::Flagged)),
                answered: flags.iter().any(|fl| matches!(fl, Flag::Answered)),
                size: f.size,
            };
            // Newest first by arrival time; the Date header can be forged or wrong.
            Some((internal.or(date).unwrap_or_default(), summary))
        })
        .collect();
    out.sort_by(|a, b| b.0.cmp(&a.0).then(b.1.uid.cmp(&a.1.uid)));
    out.into_iter().map(|(_, s)| s).collect()
}

/// Quote a string for an IMAP command.
fn imap_quote(field: &str, s: &str) -> Result<String> {
    crate::util::no_line_breaks(field, s)?;
    Ok(format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\"")))
}

pub fn build_search_query(c: &SearchCriteria) -> Result<String> {
    let mut parts = Vec::new();
    let mut non_ascii = false;
    for (key, value) in [
        ("FROM", &c.from),
        ("TO", &c.to),
        ("SUBJECT", &c.subject),
        ("TEXT", &c.text),
    ] {
        if let Some(v) = value.as_deref().map(str::trim).filter(|v| !v.is_empty()) {
            non_ascii |= !v.is_ascii();
            parts.push(format!("{key} {}", imap_quote(key, v)?));
        }
    }
    if c.unread_only {
        parts.push("UNSEEN".into());
    }
    if let Some(d) = c.since {
        parts.push(format!("SINCE {}", d.format("%-d-%b-%Y")));
    }
    if let Some(d) = c.before {
        parts.push(format!("BEFORE {}", d.format("%-d-%b-%Y")));
    }
    if parts.is_empty() {
        parts.push("ALL".into());
    }
    let query = parts.join(" ");
    Ok(if non_ascii { format!("CHARSET UTF-8 {query}") } else { query })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_query_building() {
        let c = SearchCriteria {
            from: Some("ann@example.com".into()),
            subject: Some("say \"hi\"".into()),
            unread_only: true,
            since: NaiveDate::from_ymd_opt(2026, 1, 5),
            ..Default::default()
        };
        assert_eq!(
            build_search_query(&c).unwrap(),
            r#"FROM "ann@example.com" SUBJECT "say \"hi\"" UNSEEN SINCE 5-Jan-2026"#
        );
        assert_eq!(build_search_query(&SearchCriteria::default()).unwrap(), "ALL");
        let utf = SearchCriteria {
            text: Some("café".into()),
            ..Default::default()
        };
        assert_eq!(build_search_query(&utf).unwrap(), "CHARSET UTF-8 TEXT \"café\"");
    }

    #[test]
    fn cleans_server_text() {
        assert_eq!(
            server_text(r#"code: None, info: Some("[AUTHENTICATIONFAILED] Authentication Failed")"#),
            "[AUTHENTICATIONFAILED] Authentication Failed"
        );
        assert_eq!(server_text("plain"), "plain");
    }

    #[test]
    fn picks_attachment_by_name() {
        let named: Vec<(String, String)> = ["CARD_EUR_004267_155839766.xlsx", "CARD_EUR_803308_155734668.xlsx", "a.pdf", "A.PDF"]
            .iter()
            .map(|n| (n.to_string(), "application/octet-stream".to_string()))
            .collect();
        assert_eq!(pick_by_name("CARD_EUR_803308_155734668.xlsx", &named, 1).unwrap(), 1);
        assert_eq!(pick_by_name(" card_eur_004267_155839766.XLSX ", &named, 1).unwrap(), 0);
        // Exact match wins over case-insensitive ones.
        assert_eq!(pick_by_name("A.PDF", &named, 1).unwrap(), 3);
        // Case-insensitive match is ambiguous.
        let err = pick_by_name("a.Pdf", &named, 1).unwrap_err().to_string();
        assert!(err.contains("indexes 2, 3"), "{err}");
        let err = pick_by_name("missing.txt", &named, 1).unwrap_err().to_string();
        assert!(err.starts_with("Not found") && err.contains("[1] CARD_EUR_803308_155734668.xlsx"), "{err}");
    }

    #[test]
    fn formats_sizes() {
        assert_eq!(human_size(72518), "71 KB");
        assert_eq!(human_size(25 * 1024 * 1024), "25.0 MB");
    }

    #[test]
    fn search_rejects_injection() {
        let c = SearchCriteria {
            text: Some("x\r\nA1 DELETE INBOX".into()),
            ..Default::default()
        };
        assert!(build_search_query(&c).is_err());
    }
}
