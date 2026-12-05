# icloud-mcp (Rust)

An MCP server for iCloud **Mail**, **Calendar** and **Contacts**, speaking the
standard protocols directly: IMAP and SMTP for mail, CalDAV for calendars,
CardDAV for contacts. It runs on any OS as a single binary and talks
JSON-RPC over stdio.

The tool set follows the cloud mode of
[MrGo2/icloud-mcp](https://github.com/MrGo2/icloud-mcp), without the local
AppleScript mode. That means no `set-mode` tool and no Reminders, Notes,
Messages or Safari tools, because iCloud doesn't expose those over these
protocols.

## Tools (19)

| Area | Tool | Notes |
|---|---|---|
| Server | `about` | Version, account, sender address, time zone |
| | `check-auth-status` | Logs in to IMAP, SMTP, CalDAV and CardDAV and reports each one |
| Mail | `list-emails` | `folder?`, `count?` (≤50). Newest first |
| | `read-email` | `uid`, `folder?`. Text body (HTML converted), attachment list (with `index` and MIME `part`), Message-ID. Doesn't mark the email read |
| | `get-attachment` | `uid`, `folder?`, and one of `index` / `filename` / `part`. Returns the file as base64 with name, MIME type and decoded size (≤25 MB). Doesn't mark the email read |
| | `send-email` | `to`, `subject`, `body`, `cc?`, `bcc?`, `isHtml?`, `inReplyTo?` |
| | `search-emails` | `query?`, `from?`, `to?`, `subject?`, `unreadOnly?`, `since?`, `before?`, `folder?`, `count?` |
| | `mark-as-read` | `uid`, `folder?`, `isRead?` |
| | `list-folders` | Includes special-use roles (sent, drafts, trash, junk, archive) |
| Calendar | `list-calendars` | URL, color, writable, component types |
| | `list-events` | `count?`, `daysAhead?` (≤365), `calendarUrl?`. Recurring events are expanded into occurrences |
| | `create-event` | `summary`, `start`, `end?`, `description?`, `location?`, `calendarUrl?`. Plain dates make an all-day event |
| | `update-event` | `eventUrl` plus any of `summary`, `start`, `end`, `description`, `location` |
| | `delete-event` | `eventUrl` |
| Contacts | `list-contacts` | `count?`, `offset?` |
| | `search-contacts` | `query`, `count?`. Phone matching ignores formatting |
| | `read-contact` | `contactUrl` |
| | `create-contact` | `displayName?`, `firstName?`, `lastName?`, `email?`, `phone?`, `organization?`, `title?`, `notes?` |
| | `delete-contact` | `contactUrl` |

Every tool declares MCP annotations (read-only, destructive, idempotent,
open-world). Every list tool returns typed `structuredContent` with an
`outputSchema`, alongside readable text.

## Setup

1. Create an **app-specific password**: [account.apple.com](https://account.apple.com) →
   Sign-In and Security → App-Specific Passwords. Your normal Apple ID
   password won't work, and the account needs two-factor authentication.
2. Build the server:

   ```bash
   cargo build --release
   # binary: target/release/icloud-mcp
   ```

3. Register it with your client.

   **Claude Code**

   ```bash
   claude mcp add --transport stdio icloud \
     --env ICLOUD_EMAIL=you@icloud.com \
     --env ICLOUD_APP_PASSWORD=xxxx-xxxx-xxxx-xxxx \
     -- /path/to/icloud-mcp-rs/target/release/icloud-mcp
   ```

   **Claude Desktop** (`claude_desktop_config.json`)

   ```json
   {
     "mcpServers": {
       "icloud": {
         "command": "/path/to/icloud-mcp-rs/target/release/icloud-mcp",
         "env": {
           "ICLOUD_EMAIL": "you@icloud.com",
           "ICLOUD_APP_PASSWORD": "xxxx-xxxx-xxxx-xxxx"
         }
       }
     }
   }
   ```

4. Call `check-auth-status` to confirm all four services accept the login.

### Configuration

| Variable | Required | Purpose |
|---|---|---|
| `ICLOUD_EMAIL` | yes | Login for all four protocols, usually your `@icloud.com` address |
| `ICLOUD_APP_PASSWORD` | yes | App-specific password |
| `ICLOUD_FROM` | no | From address for outgoing mail (an alias or custom domain). Defaults to `ICLOUD_EMAIL` |
| `ICLOUD_FROM_NAME` | no | Display name for outgoing mail |
| `ICLOUD_TIMEZONE` | no | IANA zone (e.g. `Europe/Madrid`) used for times without an offset and for output. Defaults to the system zone |
| `ICLOUD_MCP_LOG` | no | Log filter, e.g. `icloud_mcp=debug`. Logs go to stderr |

## Behaviour worth knowing

- **Handles.** An email is identified by its IMAP `uid` plus `folder` (UIDs
  are per folder). Events and contacts are identified by the `url` the list
  and search tools return.
- **Folders.** `inbox`, `sent`, `drafts`, `trash`, `junk` and `archive` resolve
  through IMAP SPECIAL-USE, so they work whatever the folder is actually
  called. Any name from `list-folders` also works, including non-ASCII names.
- **Times.** Pass ISO 8601. Without an offset, a time is read in
  `ICLOUD_TIMEZONE`. A plain date such as `2026-01-15` makes an all-day event,
  and the `end` date you pass is the last day, inclusive.
- **Updating events** rewrites only the properties you change. RRULE, EXDATE,
  attendees, alarms, overrides and unknown properties are preserved.
  `SEQUENCE` is incremented, and the write uses `If-Match`, so a concurrent
  edit fails instead of being overwritten. Moving `start` without `end` keeps
  the duration.
- **Recurring events.** `list-events` asks the server to expand occurrences.
  An event URL refers to the whole series, so `update-event` and
  `delete-event` act on every occurrence.
- **Attachments.** `read-email` gives each attachment a 0-based `index` and
  its IMAP MIME `part` number. `get-attachment` takes `uid` + `folder` and
  one of `index`, `filename` (exact match preferred, else case-insensitive;
  ambiguous names are refused) or `part`. It reads the MIME structure with
  `BODYSTRUCTURE`, then fetches only that part with `UID FETCH … BODY.PEEK[<part>]`
  from a folder opened with `EXAMINE`, so the `\Seen` flag never changes.
  Base64 and quoted-printable are decoded; 7bit/8bit/binary are returned as is.
  The result (`structuredContent`, and the same data in the text block) is:

  ```json
  {
    "uid": 28407, "folder": "INBOX", "index": 0, "part": "2",
    "filename": "statement.xlsx",
    "contentType": "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
    "size": 72518, "transferEncoding": "base64",
    "contentBase64": "UEsDBBQABgAIAAAAIQ…"
  }
  ```

  `size` is the decoded file size in bytes. Attachments larger than 25 MB
  (decoded) are refused with a "Too large" error, before download when the
  encoded size already shows it.
- **Contacts** are cached in memory per address book and refetched only when
  the address book's CTag changes. Contact groups are skipped.

## Security model

- stdio only. The server opens no ports.
- The password is held in a type that never prints. It is sent only to
  `imap.mail.me.com`, `smtp.mail.me.com` and `*.icloud.com` over TLS.
- Every CalDAV/CardDAV request, including redirects and any URL the model
  passes in (`eventUrl`, `contactUrl`, `calendarUrl`), must be
  `https://*.icloud.com`. Anything else is refused before credentials are
  attached.
- Delete and update refuse collection URLs (paths ending in `/`), so a
  mixed-up handle can't delete a whole calendar or address book.
- IMAP search terms and mail headers reject CR/LF, so input can't inject
  protocol commands.
- Nothing is written to disk.

## Development

```bash
cargo test     # unit tests: iCalendar/vCard parsing and editing, WebDAV XML, IMAP quoting, mUTF-7, dates, MIME parts and transfer decoding
cargo clippy --all-targets
```

Layout:

```
src/
├── main.rs          stdio entry point, logging, TLS provider
├── server.rs        MCP tools (rmcp)
├── config.rs        environment configuration
├── error.rs         error type → readable tool errors
├── util.rs          time parsing, truncation, modified UTF-7
├── contentline.rs   shared iCalendar/vCard line syntax
├── dav.rs           WebDAV client, discovery, multistatus parsing, URL allow-list
├── email/           IMAP (pooled session, auto-reconnect), SMTP, MIME part numbering and decoding
├── calendar/        CalDAV client and iCalendar handling
└── contacts/        CardDAV client and vCard handling
```
