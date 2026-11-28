//! Small helpers shared across modules: time parsing and formatting, text
//! truncation, and IMAP's modified UTF-7 mailbox-name encoding.

use chrono::{DateTime, NaiveDate, NaiveDateTime, SecondsFormat, TimeZone, Utc};
use chrono_tz::Tz;

use crate::error::{Error, Result};

/// A user-supplied point in time: either a calendar date (all-day) or an instant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimeInput {
    Date(NaiveDate),
    Instant(DateTime<Utc>),
}

/// Parse an ISO 8601 date or date-time.
///
/// `2026-01-15` is a date; `2026-01-15T10:00:00Z` and `...+01:00` are
/// instants; a date-time without an offset (`2026-01-15T10:00`) is read in `tz`.
pub fn parse_time_input(s: &str, tz: Tz) -> Result<TimeInput> {
    let s = s.trim();
    if let Ok(d) = NaiveDate::parse_from_str(s, "%Y-%m-%d") {
        return Ok(TimeInput::Date(d));
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(s) {
        return Ok(TimeInput::Instant(dt.with_timezone(&Utc)));
    }
    for fmt in [
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%dT%H:%M:%S",
        "%Y-%m-%dT%H:%M",
        "%Y-%m-%d %H:%M:%S",
        "%Y-%m-%d %H:%M",
    ] {
        if let Ok(naive) = NaiveDateTime::parse_from_str(s, fmt) {
            return Ok(TimeInput::Instant(localize(naive, tz).with_timezone(&Utc)));
        }
    }
    Err(Error::invalid(format!(
        "Invalid date/time {s:?}. Use ISO 8601, e.g. 2026-01-15T10:00:00, \
         2026-01-15T10:00:00+01:00 or 2026-01-15 for an all-day date."
    )))
}

/// Interpret a wall-clock time in `tz`, resolving DST ambiguity to the
/// earlier instant and DST gaps to the first valid time after the gap.
pub fn localize(naive: NaiveDateTime, tz: Tz) -> DateTime<Tz> {
    if let Some(dt) = tz.from_local_datetime(&naive).earliest() {
        return dt;
    }
    for minutes in (15..=180).step_by(15) {
        if let Some(dt) = tz
            .from_local_datetime(&(naive + chrono::Duration::minutes(minutes)))
            .earliest()
        {
            return dt;
        }
    }
    tz.from_utc_datetime(&naive)
}

/// RFC 3339 in the display zone, e.g. `2026-01-15T10:00:00+01:00`.
pub fn iso(dt: DateTime<Utc>, tz: Tz) -> String {
    dt.with_timezone(&tz)
        .to_rfc3339_opts(SecondsFormat::Secs, true)
}

/// Truncate to at most `max` characters, on a char boundary.
pub fn truncate_chars(s: &str, max: usize) -> (String, bool) {
    match s.char_indices().nth(max) {
        Some((idx, _)) => (s[..idx].to_string(), true),
        None => (s.to_string(), false),
    }
}

pub fn digits_only(s: &str) -> String {
    s.chars().filter(|c| c.is_ascii_digit()).collect()
}

/// Reject control characters that could break a line-based protocol.
pub fn no_line_breaks(field: &str, value: &str) -> Result<()> {
    if value.chars().any(|c| c == '\r' || c == '\n' || c == '\0') {
        return Err(Error::invalid(format!("{field} must not contain line breaks")));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Modified UTF-7 (RFC 3501 §5.1.3), used for IMAP mailbox names.
// ---------------------------------------------------------------------------

const MUTF7_ALPHABET: &[u8; 64] =
    b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+,";

fn b64_encode(bytes: &[u8]) -> String {
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        let chars = chunk.len() + 1;
        for i in 0..chars {
            let idx = (n >> (18 - 6 * i)) & 0x3f;
            out.push(MUTF7_ALPHABET[idx as usize] as char);
        }
    }
    out
}

fn b64_decode(s: &str) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let mut buf: u32 = 0;
    let mut bits = 0;
    for c in s.bytes() {
        let v = MUTF7_ALPHABET.iter().position(|&a| a == c)? as u32;
        buf = (buf << 6) | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buf >> bits) as u8);
            buf &= (1 << bits) - 1;
        }
    }
    Some(out)
}

#[cfg_attr(not(test), allow(dead_code))]
pub fn mutf7_encode(s: &str) -> String {
    let mut out = String::new();
    let mut pending: Vec<u16> = Vec::new();
    let flush = |pending: &mut Vec<u16>, out: &mut String| {
        if pending.is_empty() {
            return;
        }
        let bytes: Vec<u8> = pending.iter().flat_map(|u| u.to_be_bytes()).collect();
        out.push('&');
        out.push_str(&b64_encode(&bytes));
        out.push('-');
        pending.clear();
    };
    for c in s.chars() {
        if ('\x20'..='\x7e').contains(&c) {
            flush(&mut pending, &mut out);
            if c == '&' {
                out.push_str("&-");
            } else {
                out.push(c);
            }
        } else {
            let mut buf = [0u16; 2];
            pending.extend_from_slice(c.encode_utf16(&mut buf));
        }
    }
    flush(&mut pending, &mut out);
    out
}

/// Decode a modified UTF-7 name. Malformed input is returned unchanged.
pub fn mutf7_decode(s: &str) -> String {
    let mut out = String::new();
    let mut rest = s;
    while let Some(start) = rest.find('&') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        let Some(end) = after.find('-') else {
            return s.to_string();
        };
        let encoded = &after[..end];
        if encoded.is_empty() {
            out.push('&');
        } else {
            let Some(bytes) = b64_decode(encoded) else {
                return s.to_string();
            };
            let units: Vec<u16> = bytes
                .chunks_exact(2)
                .map(|p| u16::from_be_bytes([p[0], p[1]]))
                .collect();
            match String::from_utf16(&units) {
                Ok(text) => out.push_str(&text),
                Err(_) => return s.to_string(),
            }
        }
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mutf7_round_trip() {
        for name in ["INBOX", "Sent Messages", "Café & Co", "日本語", "a&b", "😀 emoji"] {
            assert_eq!(mutf7_decode(&mutf7_encode(name)), name, "{name}");
        }
    }

    #[test]
    fn mutf7_known_vectors() {
        // From RFC 3501 §5.1.3.
        assert_eq!(mutf7_encode("~peter/mail/台北/日本語"), "~peter/mail/&U,BTFw-/&ZeVnLIqe-");
        assert_eq!(mutf7_decode("&U,BTFw-"), "台北");
        assert_eq!(mutf7_encode("&"), "&-");
    }

    #[test]
    fn parses_time_inputs() {
        let tz: Tz = "Europe/Madrid".parse().unwrap();
        assert_eq!(
            parse_time_input("2026-01-15", tz).unwrap(),
            TimeInput::Date(NaiveDate::from_ymd_opt(2026, 1, 15).unwrap())
        );
        let TimeInput::Instant(dt) = parse_time_input("2026-01-15T10:00", tz).unwrap() else {
            panic!()
        };
        assert_eq!(dt.to_rfc3339(), "2026-01-15T09:00:00+00:00");
        let TimeInput::Instant(dt) = parse_time_input("2026-07-01T10:00:00Z", tz).unwrap() else {
            panic!()
        };
        assert_eq!(iso(dt, tz), "2026-07-01T12:00:00+02:00");
        assert!(parse_time_input("tomorrow", tz).is_err());
    }

    #[test]
    fn dst_gap_moves_forward() {
        let tz: Tz = "Europe/Madrid".parse().unwrap();
        // 2026-03-29 02:30 does not exist in Madrid.
        let naive = NaiveDate::from_ymd_opt(2026, 3, 29)
            .unwrap()
            .and_hms_opt(2, 30, 0)
            .unwrap();
        assert_eq!(localize(naive, tz).to_rfc3339(), "2026-03-29T03:00:00+02:00");
    }

    #[test]
    fn truncates_on_char_boundary() {
        assert_eq!(truncate_chars("héllo", 2), ("hé".to_string(), true));
        assert_eq!(truncate_chars("hi", 5), ("hi".to_string(), false));
    }
}
