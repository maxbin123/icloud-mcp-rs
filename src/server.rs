//! MCP tool definitions.
//!
//! Failures come back as `isError: true` tool results with a readable
//! message, never as JSON-RPC errors, so the model can see what went wrong.

use std::sync::Arc;

use chrono::NaiveDate;
use rmcp::handler::server::common::schema_for_output;
use rmcp::handler::server::{router::tool::ToolRouter, wrapper::Parameters};
use rmcp::model::{
    CallToolResult, ContentBlock, Implementation, ServerCapabilities, ServerConfig,
};
use rmcp::{ErrorData as McpError, ServerHandler, tool, tool_handler, tool_router};
use schemars::JsonSchema;
use serde::{Deserialize, Deserializer, Serialize};

use crate::calendar::{self, CalDav, Calendar, Event, ical::EventChanges};
use crate::config::{Config, MAX_RESULTS};
use crate::contacts::{CardDav, vcard::Contact, vcard::NewContact};
use crate::email::{AttachmentSelector, EmailSummary, Folder, Imap, SearchCriteria, smtp};
use crate::error::{Error, Result};
use crate::util::parse_time_input;

type ToolResult = std::result::Result<CallToolResult, McpError>;

/// Output of every list-style tool.
#[derive(Serialize, JsonSchema)]
pub struct ListOutput<T> {
    pub items: Vec<T>,
    /// Number of items returned.
    pub total: usize,
}

/// Output of get-attachment.
#[derive(Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct AttachmentOutput {
    pub uid: u32,
    pub folder: String,
    /// Position in read-email's attachment list (0-based), if the part is listed there.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub index: Option<usize>,
    /// IMAP MIME part number.
    pub part: String,
    pub filename: String,
    pub content_type: String,
    /// Size in bytes after decoding (the real file size).
    pub size: usize,
    /// Content-Transfer-Encoding the part had on the server; already undone in contentBase64.
    pub transfer_encoding: String,
    /// The file's bytes as standard base64 (padded, no line breaks).
    pub content_base64: String,
}

#[derive(Serialize, JsonSchema)]
pub struct ContactListOutput {
    pub items: Vec<Contact>,
    /// Number of items returned.
    pub total: usize,
    /// Contacts in the whole address book.
    #[serde(rename = "available")]
    pub available: usize,
}

fn text(t: impl Into<String>) -> CallToolResult {
    CallToolResult::success(vec![ContentBlock::text(t)])
}

fn structured<T: Serialize>(t: impl Into<String>, data: &T) -> CallToolResult {
    let mut r = text(t);
    r.structured_content = serde_json::to_value(data).ok();
    r
}

fn list<T: Serialize>(t: impl Into<String>, items: Vec<T>) -> CallToolResult {
    let total = items.len();
    structured(t, &ListOutput { items, total })
}

fn fail(tool: &str, e: Error) -> CallToolResult {
    tracing::warn!("{tool}: {e}");
    CallToolResult::error(vec![ContentBlock::text(e.to_string())])
}

/// Run a handler, turning its error into an `isError` result.
async fn run(tool: &str, f: impl Future<Output = Result<CallToolResult>>) -> ToolResult {
    Ok(f.await.unwrap_or_else(|e| fail(tool, e)))
}

fn clamp_count(count: Option<u32>, default: usize) -> usize {
    count.map(|c| c as usize).unwrap_or(default).clamp(1, MAX_RESULTS)
}

fn opt(s: &Option<String>) -> Option<&str> {
    s.as_deref().map(str::trim).filter(|s| !s.is_empty())
}

/// Accept a UID as either a JSON string or number.
fn de_uid<'de, D: Deserializer<'de>>(d: D) -> std::result::Result<String, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Uid {
        S(String),
        N(u64),
    }
    Ok(match Uid::deserialize(d)? {
        Uid::S(s) => s,
        Uid::N(n) => n.to_string(),
    })
}

fn parse_uid(s: &str) -> Result<u32> {
    s.trim()
        .parse::<u32>()
        .ok()
        .filter(|u| *u > 0)
        .ok_or_else(|| Error::invalid(format!("uid must be a positive IMAP UID, got {s:?}")))
}

/// Accept an optional index as either a JSON number or a numeric string.
fn de_opt_index<'de, D: Deserializer<'de>>(d: D) -> std::result::Result<Option<u32>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Index {
        N(u32),
        S(String),
    }
    match Option::<Index>::deserialize(d)? {
        None => Ok(None),
        Some(Index::N(n)) => Ok(Some(n)),
        Some(Index::S(s)) if s.trim().is_empty() => Ok(None),
        Some(Index::S(s)) => s
            .trim()
            .parse()
            .map(Some)
            .map_err(|_| serde::de::Error::custom(format!("index must be a non-negative integer, got {s:?}"))),
    }
}

fn attachment_selector(p: &GetAttachmentParams) -> Result<AttachmentSelector> {
    let mut given = Vec::new();
    if let Some(i) = p.index {
        given.push(AttachmentSelector::Index(i as usize));
    }
    if let Some(f) = p.filename.as_deref().filter(|f| !f.trim().is_empty()) {
        given.push(AttachmentSelector::Filename(f.to_string()));
    }
    if let Some(part) = opt(&p.part) {
        given.push(AttachmentSelector::Part(part.to_string()));
    }
    match given.len() {
        1 => Ok(given.remove(0)),
        0 => Err(Error::invalid(
            "Pass which attachment to download: index (from read-email's attachment list) or filename.",
        )),
        _ => Err(Error::invalid("Pass only one of index, filename or part.")),
    }
}

fn parse_day(field: &str, s: &Option<String>) -> Result<Option<NaiveDate>> {
    let Some(s) = opt(s) else { return Ok(None) };
    let day = s.get(..10).unwrap_or(s);
    NaiveDate::parse_from_str(day, "%Y-%m-%d")
        .map(Some)
        .map_err(|_| Error::invalid(format!("{field} must be a date like 2026-01-15, got {s:?}")))
}

// ---------------------------------------------------------------------------
// Parameters
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ListEmailsParams {
    /// Folder: an alias (inbox, sent, drafts, trash, junk, archive) or a name from list-folders. Default: inbox.
    pub folder: Option<String>,
    /// Number of most recent emails to return (default 25, max 50).
    #[schemars(range(min = 1, max = 50))]
    pub count: Option<u32>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ReadEmailParams {
    /// IMAP UID from list-emails or search-emails.
    #[serde(deserialize_with = "de_uid")]
    pub uid: String,
    /// Folder the UID belongs to (UIDs are per folder). Default: inbox.
    pub folder: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct GetAttachmentParams {
    /// IMAP UID of the email, from list-emails or search-emails.
    #[serde(deserialize_with = "de_uid")]
    pub uid: String,
    /// Folder the UID belongs to (UIDs are per folder). Default: inbox.
    pub folder: Option<String>,
    /// Attachment `index` from read-email (0-based). Pass this or filename.
    #[serde(default, deserialize_with = "de_opt_index")]
    #[schemars(with = "Option<u32>")]
    pub index: Option<u32>,
    /// Attachment file name as read-email shows it. An exact match is preferred; otherwise case is ignored.
    pub filename: Option<String>,
    /// Alternatively, the IMAP MIME part number from read-email's `part` (e.g. "2" or "1.3").
    pub part: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct SendEmailParams {
    /// Recipient address(es), comma-separated. `Name <addr>` is accepted.
    pub to: String,
    pub subject: String,
    pub body: String,
    /// CC recipient(s), comma-separated.
    pub cc: Option<String>,
    /// BCC recipient(s), comma-separated.
    pub bcc: Option<String>,
    /// Treat `body` as HTML; a plain-text alternative is generated. Default: false.
    #[serde(default)]
    pub is_html: bool,
    /// Message-ID of the email being replied to (from read-email), so the reply threads correctly.
    pub in_reply_to: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct SearchEmailsParams {
    /// Text to find anywhere in the message (headers and body).
    pub query: Option<String>,
    /// Sender address or name contains this.
    pub from: Option<String>,
    /// Recipient address or name contains this.
    pub to: Option<String>,
    /// Subject contains this.
    pub subject: Option<String>,
    /// Only unread messages.
    #[serde(default)]
    pub unread_only: bool,
    /// Only messages on or after this date (YYYY-MM-DD).
    pub since: Option<String>,
    /// Only messages before this date (YYYY-MM-DD).
    pub before: Option<String>,
    /// Folder to search (alias or name from list-folders). Default: inbox.
    pub folder: Option<String>,
    /// Max results, newest first (default 25, max 50).
    #[schemars(range(min = 1, max = 50))]
    pub count: Option<u32>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct MarkAsReadParams {
    /// IMAP UID from list-emails or search-emails.
    #[serde(deserialize_with = "de_uid")]
    pub uid: String,
    /// Folder the UID belongs to. Default: inbox.
    pub folder: Option<String>,
    /// true marks read, false marks unread. Default: true.
    pub is_read: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ListEventsParams {
    /// Max events to return (default 25, max 50).
    #[schemars(range(min = 1, max = 50))]
    pub count: Option<u32>,
    /// Days to look ahead from now (default 30, max 365).
    #[schemars(range(min = 1, max = 365))]
    pub days_ahead: Option<u32>,
    /// Only this calendar (url or name from list-calendars). Default: all event calendars.
    pub calendar_url: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct CreateEventParams {
    /// Event title.
    pub summary: String,
    /// ISO 8601 start, e.g. 2026-01-15T10:00:00 (configured time zone), 2026-01-15T10:00:00+01:00, or 2026-01-15 for an all-day event.
    pub start: String,
    /// ISO 8601 end, same form as start. For all-day events this is the last day (inclusive). Default: 1 hour after start, or a single day.
    pub end: Option<String>,
    pub description: Option<String>,
    pub location: Option<String>,
    /// Calendar url or name from list-calendars. Default: the first writable calendar.
    pub calendar_url: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct UpdateEventParams {
    /// Event url from list-events.
    pub event_url: String,
    /// New title.
    pub summary: Option<String>,
    /// New start (ISO 8601 date-time, or YYYY-MM-DD for all-day). If end is omitted the event keeps its duration.
    pub start: Option<String>,
    /// New end (same form as start; all-day end dates are inclusive).
    pub end: Option<String>,
    /// New description; an empty string removes it.
    pub description: Option<String>,
    /// New location; an empty string removes it.
    pub location: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct EventUrlParams {
    /// Event url from list-events.
    pub event_url: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ListContactsParams {
    /// Contacts to return (default 25, max 50), sorted by name.
    #[schemars(range(min = 1, max = 50))]
    pub count: Option<u32>,
    /// Skip this many contacts first, for paging. Default: 0.
    pub offset: Option<u32>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct SearchContactsParams {
    /// Matches name, nickname, organization, email and phone (phone matching ignores formatting).
    pub query: String,
    /// Max results (default 25, max 50).
    #[schemars(range(min = 1, max = 50))]
    pub count: Option<u32>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ContactUrlParams {
    /// Contact url from list-contacts or search-contacts.
    pub contact_url: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct CreateContactParams {
    /// Full display name. Default: first + last name.
    pub display_name: Option<String>,
    pub first_name: Option<String>,
    pub last_name: Option<String>,
    pub email: Option<String>,
    pub phone: Option<String>,
    pub organization: Option<String>,
    /// Job title.
    pub title: Option<String>,
    pub notes: Option<String>,
}

// ---------------------------------------------------------------------------
// Server
// ---------------------------------------------------------------------------

struct Inner {
    cfg: Arc<Config>,
    imap: Imap,
    caldav: CalDav,
    carddav: CardDav,
}

#[derive(Clone)]
pub struct ICloudServer {
    inner: Arc<Inner>,
    tool_router: ToolRouter<Self>,
}

fn email_lines(emails: &[EmailSummary]) -> String {
    emails
        .iter()
        .enumerate()
        .map(|(i, e)| {
            format!(
                "{}. {}{}\n   From: {}\n   Date: {}\n   UID: {}",
                i + 1,
                if e.unread { "[UNREAD] " } else { "" },
                e.subject,
                e.from,
                e.date.as_deref().unwrap_or("unknown"),
                e.uid
            )
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}

fn contact_lines(contacts: &[Contact], offset: usize) -> String {
    contacts
        .iter()
        .enumerate()
        .map(|(i, c)| {
            let mut line = format!("{}. {}", offset + i + 1, c.display_name);
            if let Some(e) = c.emails.first() {
                line.push_str(&format!("\n   Email: {}", e.value));
            }
            if let Some(p) = c.phones.first() {
                line.push_str(&format!("\n   Phone: {}", p.value));
            }
            if let Some(o) = &c.organization {
                line.push_str(&format!("\n   Company: {o}"));
            }
            line.push_str(&format!("\n   URL: {}", c.url));
            line
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}

fn event_lines(events: &[Event]) -> String {
    events
        .iter()
        .enumerate()
        .map(|(i, e)| {
            let when = if e.all_day {
                format!("All day: {} → {} (exclusive)", e.start, e.end)
            } else {
                format!("{} → {}", e.start, e.end)
            };
            let mut line = format!("{}. {}\n   {when}", i + 1, e.summary);
            if e.recurring {
                line.push_str("\n   Repeats (edits and deletes apply to the whole series)");
            }
            if let Some(l) = &e.location {
                line.push_str(&format!("\n   Location: {l}"));
            }
            line.push_str(&format!("\n   Calendar: {}\n   URL: {}", e.calendar, e.url));
            line
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}

#[tool_router]
impl ICloudServer {
    pub fn new(cfg: Config) -> Self {
        let cfg = Arc::new(cfg);
        Self {
            inner: Arc::new(Inner {
                imap: Imap::new(cfg.clone()),
                caldav: CalDav::new(cfg.clone()),
                carddav: CardDav::new(cfg.clone()),
                cfg,
            }),
            tool_router: Self::tool_router(),
        }
    }

    // -- auth ---------------------------------------------------------------

    #[tool(
        name = "about",
        description = "Returns information about this iCloud MCP server: version, services, whether credentials are configured, and the time zone used for dates.",
        annotations(title = "About This Server", read_only_hint = true, idempotent_hint = true, open_world_hint = false)
    )]
    async fn about(&self) -> ToolResult {
        let cfg = &self.inner.cfg;
        Ok(text(format!(
            "iCloud MCP Server v{}\n\n\
             Services: Mail (IMAP/SMTP), Calendar (CalDAV), Contacts (CardDAV)\n\
             Account: {}\n\
             Sender address: {}\n\
             Time zone: {}\n\n\
             Use check-auth-status to test the connection to each service.",
            env!("CARGO_PKG_VERSION"),
            cfg.credentials
                .as_ref()
                .map(|c| c.username.as_str())
                .unwrap_or("not configured (set ICLOUD_EMAIL and ICLOUD_APP_PASSWORD)"),
            cfg.from_address.as_deref().unwrap_or("not set"),
            cfg.timezone,
        )))
    }

    #[tool(
        name = "check-auth-status",
        description = "Logs in to each iCloud service (IMAP, SMTP, CalDAV, CardDAV) and reports which ones accept the configured credentials.",
        annotations(title = "Check Auth Status", read_only_hint = true, idempotent_hint = true, open_world_hint = true)
    )]
    async fn check_auth_status(&self) -> ToolResult {
        let i = &self.inner;
        if let Err(e) = i.cfg.credentials() {
            return Ok(fail("check-auth-status", e));
        }
        let (imap, smtp, cal, card) = tokio::join!(
            i.imap.check(),
            smtp::check(&i.cfg),
            i.caldav.check(),
            i.carddav.check(),
        );
        let line = |name: &str, r: &Result<String>| match r {
            Ok(detail) => format!("✓ {name}: OK ({detail})"),
            Err(e) => format!("✗ {name}: {e}"),
        };
        let smtp = smtp.map(|_| "authenticated".to_string());
        let lines = [
            line("Mail (IMAP)", &imap),
            line("Mail sending (SMTP)", &smtp),
            line("Calendar (CalDAV)", &cal),
            line("Contacts (CardDAV)", &card),
        ];
        let failed = [imap.is_err(), smtp.is_err(), cal.is_err(), card.is_err()];
        let body = format!(
            "Account: {}\n\n{}",
            i.cfg.credentials.as_ref().map(|c| c.username.as_str()).unwrap_or_default(),
            lines.join("\n")
        );
        Ok(if failed.iter().all(|f| *f) {
            CallToolResult::error(vec![ContentBlock::text(body)])
        } else {
            text(body)
        })
    }

    // -- mail ---------------------------------------------------------------

    #[tool(
        name = "list-emails",
        description = "Lists the most recent emails in a folder (inbox by default), newest first. Each item carries the IMAP uid that read-email and mark-as-read take, together with the same folder.",
        output_schema = schema_for_output::<ListOutput<EmailSummary>>(),
        annotations(title = "List Emails", read_only_hint = true, idempotent_hint = true, open_world_hint = true)
    )]
    async fn list_emails(&self, Parameters(p): Parameters<ListEmailsParams>) -> ToolResult {
        run("list-emails", async {
            let folder = opt(&p.folder).unwrap_or("INBOX");
            let emails = self
                .inner
                .imap
                .list_emails(folder, clamp_count(p.count, 25))
                .await?;
            if emails.is_empty() {
                return Ok(list(format!("No emails in {folder}."), emails));
            }
            let t = format!(
                "Emails in {} ({}):\n\n{}",
                emails[0].folder,
                emails.len(),
                email_lines(&emails)
            );
            Ok(list(t, emails))
        })
        .await
    }

    #[tool(
        name = "read-email",
        description = "Reads one email by IMAP uid: headers, plain-text body (HTML is converted to text, bodies over 50,000 characters are truncated) and attachments (name, type, size, plus the index and MIME part that get-attachment takes). Does not mark the email as read.",
        annotations(title = "Read Email", read_only_hint = true, idempotent_hint = true, open_world_hint = true)
    )]
    async fn read_email(&self, Parameters(p): Parameters<ReadEmailParams>) -> ToolResult {
        run("read-email", async {
            let uid = parse_uid(&p.uid)?;
            let folder = opt(&p.folder).unwrap_or("INBOX");
            let e = self.inner.imap.read(folder, uid).await?;
            let mut t = format!("Subject: {}\nFrom: {}\nTo: {}", e.subject, e.from, e.to);
            if !e.cc.is_empty() {
                t.push_str(&format!("\nCC: {}", e.cc));
            }
            if !e.reply_to.is_empty() {
                t.push_str(&format!("\nReply-To: {}", e.reply_to));
            }
            t.push_str(&format!(
                "\nDate: {}\nFolder: {}\nUID: {}",
                e.date.as_deref().unwrap_or("unknown"),
                e.folder,
                e.uid
            ));
            if let Some(id) = &e.message_id {
                t.push_str(&format!("\nMessage-ID: {id}"));
            }
            t.push_str(&format!("\n\n---\n\n{}", e.body));
            if e.body_truncated {
                t.push_str("\n... (truncated)");
            }
            if !e.attachments.is_empty() {
                t.push_str(&format!("\n\nAttachments ({}):", e.attachments.len()));
                for a in &e.attachments {
                    let index = a.index.map(|i| format!("[{i}] ")).unwrap_or_default();
                    let part = a.part.as_deref().map(|p| format!(", part {p}")).unwrap_or_default();
                    t.push_str(&format!(
                        "\n- {index}{} ({}, {} KB{part})",
                        a.filename,
                        a.content_type,
                        a.size.div_ceil(1024)
                    ));
                }
                t.push_str("\nUse get-attachment with the [index] or filename to download one.");
            }
            Ok(structured(t, &e))
        })
        .await
    }

    #[tool(
        name = "get-attachment",
        description = "Downloads one attachment of an email, chosen by its index from read-email's attachment list or by its file name, and returns the file as base64 with its name, MIME type and decoded size in bytes. Only that MIME part is fetched, the transfer encoding (base64, quoted-printable) is undone, and the email is not marked as read. Attachments over 25 MB are refused.",
        output_schema = schema_for_output::<AttachmentOutput>(),
        annotations(title = "Get Email Attachment", read_only_hint = true, idempotent_hint = true, open_world_hint = true)
    )]
    async fn get_attachment(&self, Parameters(p): Parameters<GetAttachmentParams>) -> ToolResult {
        run("get-attachment", async {
            use base64::Engine;
            let uid = parse_uid(&p.uid)?;
            let selector = attachment_selector(&p)?;
            let folder = opt(&p.folder).unwrap_or("INBOX");
            let a = self.inner.imap.get_attachment(folder, uid, &selector).await?;
            let out = AttachmentOutput {
                uid: a.uid,
                folder: a.folder,
                index: a.index,
                part: a.part,
                filename: a.filename,
                content_type: a.content_type,
                size: a.data.len(),
                transfer_encoding: a.transfer_encoding.to_string(),
                content_base64: base64::engine::general_purpose::STANDARD.encode(&a.data),
            };
            drop(a.data);
            let t = format!(
                "Attachment: {}\nType: {}\nSize: {} bytes\nIndex: {}\nPart: {}\nEmail: UID {} in {}\n\nContent (base64):\n{}",
                out.filename,
                out.content_type,
                out.size,
                out.index.map(|i| i.to_string()).unwrap_or_else(|| "-".into()),
                out.part,
                out.uid,
                out.folder,
                out.content_base64
            );
            Ok(structured(t, &out))
        })
        .await
    }

    #[tool(
        name = "send-email",
        description = "Sends an email immediately from the configured iCloud address over SMTP. There is no draft step: the message goes out as soon as the tool runs. Supports CC, BCC, HTML bodies, and replying in-thread via inReplyTo (the Message-ID from read-email).",
        annotations(title = "Send Email", read_only_hint = false, destructive_hint = true, idempotent_hint = false, open_world_hint = true)
    )]
    async fn send_email(&self, Parameters(p): Parameters<SendEmailParams>) -> ToolResult {
        run("send-email", async {
            let sent = smtp::send(
                &self.inner.cfg,
                &smtp::OutgoingEmail {
                    to: &p.to,
                    cc: opt(&p.cc),
                    bcc: opt(&p.bcc),
                    subject: &p.subject,
                    body: &p.body,
                    is_html: p.is_html,
                    in_reply_to: opt(&p.in_reply_to),
                },
            )
            .await?;
            let mut t = format!("Email sent.\n\nTo: {}", p.to);
            if let Some(cc) = opt(&p.cc) {
                t.push_str(&format!("\nCC: {cc}"));
            }
            t.push_str(&format!(
                "\nSubject: {}\nRecipients: {}\nMessage-ID: {}",
                p.subject, sent.recipients, sent.message_id
            ));
            Ok(text(t))
        })
        .await
    }

    #[tool(
        name = "search-emails",
        description = "Searches one folder (inbox by default) on the server. Filters combine with AND: free text, sender, recipient, subject, unread state and a date range. Returns the newest matches with the same fields as list-emails.",
        output_schema = schema_for_output::<ListOutput<EmailSummary>>(),
        annotations(title = "Search Emails", read_only_hint = true, idempotent_hint = true, open_world_hint = true)
    )]
    async fn search_emails(&self, Parameters(p): Parameters<SearchEmailsParams>) -> ToolResult {
        run("search-emails", async {
            let criteria = SearchCriteria {
                text: opt(&p.query).map(str::to_string),
                from: opt(&p.from).map(str::to_string),
                to: opt(&p.to).map(str::to_string),
                subject: opt(&p.subject).map(str::to_string),
                unread_only: p.unread_only,
                since: parse_day("since", &p.since)?,
                before: parse_day("before", &p.before)?,
            };
            let folder = opt(&p.folder).unwrap_or("INBOX");
            let emails = self
                .inner
                .imap
                .search(folder, &criteria, clamp_count(p.count, 25))
                .await?;
            if emails.is_empty() {
                return Ok(list(format!("No emails in {folder} match the search."), emails));
            }
            let t = format!(
                "Search results in {} ({}):\n\n{}",
                emails[0].folder,
                emails.len(),
                email_lines(&emails)
            );
            Ok(list(t, emails))
        })
        .await
    }

    #[tool(
        name = "mark-as-read",
        description = "Marks an email as read or unread by IMAP uid.",
        annotations(title = "Mark Email Read/Unread", read_only_hint = false, destructive_hint = false, idempotent_hint = true, open_world_hint = true)
    )]
    async fn mark_as_read(&self, Parameters(p): Parameters<MarkAsReadParams>) -> ToolResult {
        run("mark-as-read", async {
            let uid = parse_uid(&p.uid)?;
            let read = p.is_read.unwrap_or(true);
            let folder = opt(&p.folder).unwrap_or("INBOX");
            self.inner.imap.set_seen(folder, uid, read).await?;
            Ok(text(format!(
                "Email {uid} in {folder} marked as {}.",
                if read { "read" } else { "unread" }
            )))
        })
        .await
    }

    #[tool(
        name = "list-folders",
        description = "Lists all mail folders with their special-use role (inbox, sent, drafts, trash, junk, archive) where the server reports one.",
        output_schema = schema_for_output::<ListOutput<Folder>>(),
        annotations(title = "List Mail Folders", read_only_hint = true, idempotent_hint = true, open_world_hint = true)
    )]
    async fn list_folders(&self) -> ToolResult {
        run("list-folders", async {
            let folders = self.inner.imap.list_folders().await?;
            let lines: Vec<String> = folders
                .iter()
                .map(|f| match &f.role {
                    Some(r) => format!("- {} ({r})", f.name),
                    None => format!("- {}", f.name),
                })
                .collect();
            Ok(list(format!("Mail folders:\n\n{}", lines.join("\n")), folders))
        })
        .await
    }

    // -- calendar -----------------------------------------------------------

    #[tool(
        name = "list-calendars",
        description = "Lists the account's calendars with the url that create-event and list-events take as calendarUrl, plus whether each is writable.",
        output_schema = schema_for_output::<ListOutput<Calendar>>(),
        annotations(title = "List Calendars", read_only_hint = true, idempotent_hint = true, open_world_hint = true)
    )]
    async fn list_calendars(&self) -> ToolResult {
        run("list-calendars", async {
            let cals = self.inner.caldav.list_calendars().await?;
            if cals.is_empty() {
                return Ok(list("No calendars found.", cals));
            }
            let lines: Vec<String> = cals
                .iter()
                .enumerate()
                .map(|(i, c)| {
                    format!(
                        "{}. {}{}{}\n   URL: {}",
                        i + 1,
                        c.name,
                        if c.writable { "" } else { " (read-only)" },
                        if c.components.iter().any(|x| x == "VEVENT") || c.components.is_empty() {
                            ""
                        } else {
                            " (no events)"
                        },
                        c.url
                    )
                })
                .collect();
            Ok(list(
                format!("Calendars ({}):\n\n{}", cals.len(), lines.join("\n\n")),
                cals,
            ))
        })
        .await
    }

    #[tool(
        name = "list-events",
        description = "Lists upcoming events from now through a look-ahead window (30 days by default, up to 365), across all calendars or one. Recurring events appear once per occurrence. Each event carries the url that update-event and delete-event take as eventUrl; for a recurring event that url is the whole series.",
        output_schema = schema_for_output::<ListOutput<Event>>(),
        annotations(title = "List Events", read_only_hint = true, idempotent_hint = true, open_world_hint = true)
    )]
    async fn list_events(&self, Parameters(p): Parameters<ListEventsParams>) -> ToolResult {
        run("list-events", async {
            let days = p.days_ahead.unwrap_or(30).clamp(1, 365);
            let events = self
                .inner
                .caldav
                .list_events(clamp_count(p.count, 25), i64::from(days), opt(&p.calendar_url))
                .await?;
            if events.is_empty() {
                return Ok(list(format!("No events in the next {days} days."), events));
            }
            let t = format!(
                "Upcoming events, next {days} days ({}), times in {}:\n\n{}",
                events.len(),
                self.inner.cfg.timezone,
                event_lines(&events)
            );
            Ok(list(t, events))
        })
        .await
    }

    #[tool(
        name = "create-event",
        description = "Creates a calendar event. Pass date-times for a timed event or plain dates (YYYY-MM-DD) for an all-day event, where end is the last day, inclusive. Times without an offset use the server's configured time zone.",
        annotations(title = "Create Event", read_only_hint = false, destructive_hint = false, idempotent_hint = false, open_world_hint = true)
    )]
    async fn create_event(&self, Parameters(p): Parameters<CreateEventParams>) -> ToolResult {
        run("create-event", async {
            let tz = self.inner.cfg.timezone;
            if p.summary.trim().is_empty() {
                return Err(Error::invalid("summary must not be empty"));
            }
            let start = parse_time_input(&p.start, tz)?;
            let end = opt(&p.end).map(|e| parse_time_input(e, tz)).transpose()?;
            let ev = self
                .inner
                .caldav
                .create_event(
                    p.summary.trim(),
                    start,
                    end,
                    opt(&p.description),
                    opt(&p.location),
                    opt(&p.calendar_url),
                )
                .await?;
            let mut t = format!(
                "Event created.\n\nTitle: {}\nStart: {}\nEnd: {}",
                p.summary.trim(),
                ev.start,
                ev.end
            );
            if let Some(l) = opt(&p.location) {
                t.push_str(&format!("\nLocation: {l}"));
            }
            t.push_str(&format!(
                "\nCalendar: {}\nUID: {}\nURL: {}",
                ev.calendar, ev.uid, ev.url
            ));
            Ok(text(t))
        })
        .await
    }

    #[tool(
        name = "update-event",
        description = "Updates an existing event; only the fields you pass change. Recurrence rules, invitees, alarms and any other properties are preserved. Moving the start without an end keeps the duration. For a recurring event this changes the whole series.",
        annotations(title = "Update Event", read_only_hint = false, destructive_hint = true, idempotent_hint = true, open_world_hint = true)
    )]
    async fn update_event(&self, Parameters(p): Parameters<UpdateEventParams>) -> ToolResult {
        run("update-event", async {
            let tz = self.inner.cfg.timezone;
            let changes = EventChanges {
                summary: p.summary.clone(),
                description: p.description.clone(),
                location: p.location.clone(),
                start: opt(&p.start)
                    .map(|s| parse_time_input(s, tz))
                    .transpose()?
                    .map(Into::into),
                end: opt(&p.end)
                    .map(|s| parse_time_input(s, tz))
                    .transpose()?
                    .map(calendar::end_input),
            };
            let nothing = changes.summary.is_none()
                && changes.description.is_none()
                && changes.location.is_none()
                && changes.start.is_none()
                && changes.end.is_none();
            if nothing {
                return Err(Error::invalid(
                    "Nothing to update. Pass at least one of: summary, start, end, description, location.",
                ));
            }
            let url = self.inner.caldav.update_event(&p.event_url, changes).await?;
            let mut changed = Vec::new();
            for (k, v) in [
                ("summary", &p.summary),
                ("start", &p.start),
                ("end", &p.end),
                ("description", &p.description),
                ("location", &p.location),
            ] {
                if let Some(v) = v {
                    changed.push(format!("{k}: {v}"));
                }
            }
            Ok(text(format!("Event updated.\n\n{}\nURL: {url}", changed.join("\n"))))
        })
        .await
    }

    #[tool(
        name = "delete-event",
        description = "Permanently deletes an event by its url from list-events. For a recurring event this deletes the whole series.",
        annotations(title = "Delete Event", read_only_hint = false, destructive_hint = true, idempotent_hint = true, open_world_hint = true)
    )]
    async fn delete_event(&self, Parameters(p): Parameters<EventUrlParams>) -> ToolResult {
        run("delete-event", async {
            let url = self.inner.caldav.delete_event(&p.event_url).await?;
            Ok(text(format!("Event deleted.\nURL: {url}")))
        })
        .await
    }

    // -- contacts -----------------------------------------------------------

    #[tool(
        name = "list-contacts",
        description = "Lists contacts sorted by name, up to 50 per call; use offset to page. For a targeted lookup, search-contacts is faster than paging. Each item carries the url that read-contact and delete-contact take.",
        output_schema = schema_for_output::<ContactListOutput>(),
        annotations(title = "List Contacts", read_only_hint = true, idempotent_hint = true, open_world_hint = true)
    )]
    async fn list_contacts(&self, Parameters(p): Parameters<ListContactsParams>) -> ToolResult {
        run("list-contacts", async {
            let offset = p.offset.unwrap_or(0) as usize;
            let (items, available) = self
                .inner
                .carddav
                .list(clamp_count(p.count, 25), offset)
                .await?;
            let t = if items.is_empty() {
                format!("No contacts at offset {offset} ({available} in total).")
            } else {
                format!(
                    "Contacts {}–{} of {available}:\n\n{}",
                    offset + 1,
                    offset + items.len(),
                    contact_lines(&items, offset)
                )
            };
            let total = items.len();
            Ok(structured(
                t,
                &ContactListOutput {
                    items,
                    total,
                    available,
                },
            ))
        })
        .await
    }

    #[tool(
        name = "search-contacts",
        description = "Searches all contacts by name, nickname, organization, email or phone number. Phone matching ignores spaces, dashes and other formatting.",
        output_schema = schema_for_output::<ListOutput<Contact>>(),
        annotations(title = "Search Contacts", read_only_hint = true, idempotent_hint = true, open_world_hint = true)
    )]
    async fn search_contacts(&self, Parameters(p): Parameters<SearchContactsParams>) -> ToolResult {
        run("search-contacts", async {
            let items = self
                .inner
                .carddav
                .search(&p.query, clamp_count(p.count, 25))
                .await?;
            let t = if items.is_empty() {
                format!("No contacts match {:?}.", p.query)
            } else {
                format!(
                    "Contacts matching {:?} ({}):\n\n{}",
                    p.query,
                    items.len(),
                    contact_lines(&items, 0)
                )
            };
            Ok(list(t, items))
        })
        .await
    }

    #[tool(
        name = "read-contact",
        description = "Returns every detail of one contact: names, organization, title, all emails, phones, addresses and URLs with their labels, birthday and notes.",
        annotations(title = "Read Contact", read_only_hint = true, idempotent_hint = true, open_world_hint = true)
    )]
    async fn read_contact(&self, Parameters(p): Parameters<ContactUrlParams>) -> ToolResult {
        run("read-contact", async {
            let c = self.inner.carddav.read(&p.contact_url).await?;
            let labeled = |items: &[crate::contacts::vcard::Labeled]| {
                if items.is_empty() {
                    "  (none)".to_string()
                } else {
                    items
                        .iter()
                        .map(|l| format!("  - {} ({})", l.value, l.label))
                        .collect::<Vec<_>>()
                        .join("\n")
                }
            };
            let field = |v: &Option<String>| v.clone().unwrap_or_else(|| "(not set)".into());
            let mut t = format!(
                "Name: {}\nFirst name: {}\nLast name: {}",
                c.display_name,
                field(&c.first_name),
                field(&c.last_name)
            );
            if let Some(n) = &c.nickname {
                t.push_str(&format!("\nNickname: {n}"));
            }
            t.push_str(&format!(
                "\nOrganization: {}\nTitle: {}\n\nEmails:\n{}\n\nPhones:\n{}",
                field(&c.organization),
                field(&c.title),
                labeled(&c.emails),
                labeled(&c.phones)
            ));
            if !c.addresses.is_empty() {
                t.push_str(&format!("\n\nAddresses:\n{}", labeled(&c.addresses)));
            }
            if !c.urls.is_empty() {
                t.push_str(&format!("\n\nURLs:\n{}", labeled(&c.urls)));
            }
            if let Some(b) = &c.birthday {
                t.push_str(&format!("\n\nBirthday: {b}"));
            }
            t.push_str(&format!(
                "\n\nNotes: {}\n\nURL: {}\nUID: {}",
                c.notes.as_deref().unwrap_or("(none)"),
                c.url,
                c.uid
            ));
            Ok(structured(t, &c))
        })
        .await
    }

    #[tool(
        name = "create-contact",
        description = "Creates a contact in the iCloud address book. Every field is optional, but pass at least a name (displayName, or firstName/lastName) or an organization, plus any known email, phone, job title or notes.",
        annotations(title = "Create Contact", read_only_hint = false, destructive_hint = false, idempotent_hint = false, open_world_hint = true)
    )]
    async fn create_contact(&self, Parameters(p): Parameters<CreateContactParams>) -> ToolResult {
        run("create-contact", async {
            let new = NewContact {
                display_name: opt(&p.display_name),
                first_name: opt(&p.first_name),
                last_name: opt(&p.last_name),
                email: opt(&p.email),
                phone: opt(&p.phone),
                organization: opt(&p.organization),
                title: opt(&p.title),
                notes: opt(&p.notes),
            };
            let (url, uid, name) = self.inner.carddav.create(&new).await?;
            let mut t = format!("Contact created.\n\nName: {name}");
            for (k, v) in [("Email", &p.email), ("Phone", &p.phone), ("Organization", &p.organization)] {
                if let Some(v) = opt(v) {
                    t.push_str(&format!("\n{k}: {v}"));
                }
            }
            t.push_str(&format!("\nUID: {uid}\nURL: {url}"));
            Ok(text(t))
        })
        .await
    }

    #[tool(
        name = "delete-contact",
        description = "Permanently deletes a contact by the url from list-contacts or search-contacts. There is no undo through this server.",
        annotations(title = "Delete Contact", read_only_hint = false, destructive_hint = true, idempotent_hint = true, open_world_hint = true)
    )]
    async fn delete_contact(&self, Parameters(p): Parameters<ContactUrlParams>) -> ToolResult {
        run("delete-contact", async {
            let url = self.inner.carddav.delete(&p.contact_url).await?;
            Ok(text(format!("Contact deleted.\nURL: {url}")))
        })
        .await
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for ICloudServer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(
                Implementation::new("icloud-mcp", env!("CARGO_PKG_VERSION"))
                    .with_title("iCloud MCP"),
            )
            .with_instructions(format!(
                "Access to iCloud Mail (IMAP/SMTP), Calendar (CalDAV) and Contacts (CardDAV).\n\n\
                 Handles: emails are addressed by IMAP uid plus folder; events and contacts by the \
                 url returned from the list/search tools. Dates without an offset are read in \
                 {tz}, and results are shown in {tz}.\n\
                 send-email sends immediately and delete-* cannot be undone, so confirm with the \
                 user first.",
                tz = self.inner.cfg.timezone
            ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn params(json: serde_json::Value) -> GetAttachmentParams {
        serde_json::from_value(json).unwrap()
    }

    #[test]
    fn get_attachment_selector() {
        let p = params(serde_json::json!({"uid": 28407, "index": 1}));
        assert!(matches!(attachment_selector(&p).unwrap(), AttachmentSelector::Index(1)));
        let p = params(serde_json::json!({"uid": "28407", "folder": "INBOX", "index": "0"}));
        assert!(matches!(attachment_selector(&p).unwrap(), AttachmentSelector::Index(0)));
        let p = params(serde_json::json!({"uid": 1, "filename": "CARD_EUR_004267_155839766.xlsx"}));
        assert!(matches!(attachment_selector(&p).unwrap(), AttachmentSelector::Filename(f) if f == "CARD_EUR_004267_155839766.xlsx"));
        let p = params(serde_json::json!({"uid": 1, "part": " 1.2 "}));
        assert!(matches!(attachment_selector(&p).unwrap(), AttachmentSelector::Part(s) if s == "1.2"));

        let none = params(serde_json::json!({"uid": 1, "filename": " "}));
        assert!(attachment_selector(&none).unwrap_err().to_string().contains("index"));
        let both = params(serde_json::json!({"uid": 1, "index": 0, "filename": "a.pdf"}));
        assert!(attachment_selector(&both).unwrap_err().to_string().contains("only one"));
        assert!(serde_json::from_value::<GetAttachmentParams>(serde_json::json!({"uid": 1, "index": "-1"})).is_err());
        assert!(serde_json::from_value::<GetAttachmentParams>(serde_json::json!({"uid": 1, "index": -1})).is_err());
    }
}
