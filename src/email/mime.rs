//! MIME structure helpers for attachments: IMAP part numbering, deciding
//! which parts are attachments, and undoing Content-Transfer-Encoding.
//!
//! `read-email` lists attachments with mail-parser over the full message,
//! while `get-attachment` works from BODYSTRUCTURE so it never downloads more
//! than the one part it returns. [`leaves`] therefore follows mail-parser's
//! rules for what counts as an attachment, and both tools number attachments
//! from the same BODYSTRUCTURE walk, so an `index` from read-email always
//! names the same part in get-attachment.

use std::collections::HashMap;

use async_imap::imap_proto::{BodyContentCommon, BodyStructure, ContentEncoding};
use base64::Engine;
use base64::engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig};
use mail_parser::{Message, PartType};

/// Content-Transfer-Encoding of one part.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransferEncoding {
    SevenBit,
    EightBit,
    Binary,
    Base64,
    QuotedPrintable,
    /// Anything else (e.g. x-uuencode); returned undecoded.
    Other,
}

impl TransferEncoding {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::SevenBit => "7bit",
            Self::EightBit => "8bit",
            Self::Binary => "binary",
            Self::Base64 => "base64",
            Self::QuotedPrintable => "quoted-printable",
            Self::Other => "other",
        }
    }

    fn from_imap(e: &ContentEncoding<'_>) -> Self {
        match e {
            ContentEncoding::SevenBit => Self::SevenBit,
            ContentEncoding::EightBit => Self::EightBit,
            ContentEncoding::Binary => Self::Binary,
            ContentEncoding::Base64 => Self::Base64,
            ContentEncoding::QuotedPrintable => Self::QuotedPrintable,
            ContentEncoding::Other(s) => match s.trim().to_ascii_lowercase().as_str() {
                "7bit" | "" => Self::SevenBit,
                "8bit" => Self::EightBit,
                "binary" => Self::Binary,
                "base64" => Self::Base64,
                "quoted-printable" => Self::QuotedPrintable,
                _ => Self::Other,
            },
        }
    }

    /// Smallest plausible decoded size for `octets` encoded bytes, used to
    /// refuse an oversized part before downloading it.
    pub fn min_decoded_size(self, octets: u32) -> usize {
        let octets = octets as usize;
        match self {
            // 4 chars → 3 bytes, less line breaks (CRLF every 76 chars is
            // ~2.6%; allow for shorter lines).
            Self::Base64 => octets / 100 * 70,
            // "=XX" is the worst case: 3 bytes → 1.
            Self::QuotedPrintable => octets / 3,
            _ => octets,
        }
    }
}

/// One non-multipart part of a message, from BODYSTRUCTURE.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Leaf {
    /// IMAP section number, e.g. "2" or "1.3".
    pub part: String,
    /// Lowercase `type/subtype`.
    pub mime_type: String,
    pub encoding: TransferEncoding,
    /// Encoded size on the server.
    pub octets: u32,
    /// Whether read-email lists this part as an attachment.
    pub is_attachment: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Container {
    /// The message itself (top level, not multipart).
    Message,
    Alternative,
    Related,
    Other,
}

/// mail-parser's per-multipart parser state that decides body vs attachment.
struct Level {
    container: Container,
    in_alternative: bool,
    /// Parts seen so far at this level, including the current one.
    parts: usize,
    need_text: bool,
    need_html: bool,
}

/// Every leaf part in document order. Parts inside an attached
/// message/rfc822 are not descended into: the attached message is itself one
/// attachment, as in read-email.
pub fn leaves(bs: &BodyStructure<'_>) -> Vec<Leaf> {
    let mut out = Vec::new();
    let mut root = Level {
        container: Container::Message,
        in_alternative: false,
        parts: 0,
        need_text: true,
        need_html: true,
    };
    // A top-level multipart's children are 1, 2, …; a single-part message's
    // body is section 1.
    let path = if matches!(bs, BodyStructure::Multipart { .. }) { "" } else { "1" };
    walk(bs, path, &mut root, 0, &mut out);
    out
}

const MAX_DEPTH: usize = 32;

fn walk(bs: &BodyStructure<'_>, path: &str, level: &mut Level, depth: usize, out: &mut Vec<Leaf>) {
    level.parts += 1;
    let (common, other) = match bs {
        BodyStructure::Multipart { common, bodies, .. } => {
            if depth >= MAX_DEPTH {
                return;
            }
            let container = match common.ty.subtype.to_ascii_lowercase().as_str() {
                "alternative" => Container::Alternative,
                "related" => Container::Related,
                _ => Container::Other,
            };
            let mut child = Level {
                container,
                in_alternative: level.in_alternative || container == Container::Alternative,
                parts: 0,
                need_text: level.need_text,
                need_html: level.need_html,
            };
            for (i, b) in bodies.iter().enumerate() {
                let p = if path.is_empty() {
                    (i + 1).to_string()
                } else {
                    format!("{path}.{}", i + 1)
                };
                walk(b, &p, &mut child, depth + 1, out);
            }
            return;
        }
        BodyStructure::Basic { common, other, .. }
        | BodyStructure::Text { common, other, .. }
        | BodyStructure::Message { common, other, .. } => (common, other),
    };
    out.push(Leaf {
        part: path.to_string(),
        mime_type: format!(
            "{}/{}",
            common.ty.ty.to_ascii_lowercase(),
            common.ty.subtype.to_ascii_lowercase()
        ),
        encoding: TransferEncoding::from_imap(&other.transfer_encoding),
        octets: other.octets,
        is_attachment: is_attachment(common, level),
    });
}

/// Mirrors mail-parser 0.11's classification (`parsers/message.rs`): every
/// non-text part is an attachment; a text part is one unless it ends up as
/// (part of) the text or HTML body.
fn is_attachment(common: &BodyContentCommon<'_>, level: &mut Level) -> bool {
    if !common.ty.ty.eq_ignore_ascii_case("text") {
        return true;
    }
    let sub = common.ty.subtype.to_ascii_lowercase();
    let (is_plain, is_html) = (sub == "plain", sub == "html");
    let disposition_attachment = common
        .disposition
        .as_ref()
        .is_some_and(|d| d.ty.eq_ignore_ascii_case("attachment"));
    let has_name = common.ty.params.as_ref().is_some_and(|ps| {
        ps.iter().any(|(k, _)| {
            let k = k.to_ascii_lowercase();
            k == "name" || k.starts_with("name*")
        })
    });
    let is_inline = (is_plain || is_html)
        && !disposition_attachment
        && (level.parts == 1 || (level.container != Container::Related && !has_name));

    let (add_html, add_text) = if level.container == Container::Alternative {
        (is_html, is_plain)
    } else if is_inline {
        if level.in_alternative && (level.need_text || level.need_html) {
            if is_html {
                level.need_text = false;
            } else if is_plain {
                level.need_html = false;
            }
        }
        (level.need_html, level.need_text)
    } else {
        (false, false)
    };
    if is_html { !add_html } else { !add_text }
}

/// IMAP section number of each top-level part mail-parser produced, keyed by
/// its index in `msg.parts`. Parts of attached messages are not included.
pub fn part_numbers(msg: &Message<'_>) -> HashMap<u32, String> {
    let mut out = HashMap::new();
    match msg.parts.first().map(|p| &p.body) {
        Some(PartType::Multipart(children)) => number_children(msg, children, "", 0, &mut out),
        Some(_) => {
            out.insert(0, "1".to_string());
        }
        None => {}
    }
    out
}

fn number_children(
    msg: &Message<'_>,
    children: &[u32],
    prefix: &str,
    depth: usize,
    out: &mut HashMap<u32, String>,
) {
    if depth >= MAX_DEPTH {
        return;
    }
    for (i, &id) in children.iter().enumerate() {
        let path = if prefix.is_empty() {
            (i + 1).to_string()
        } else {
            format!("{prefix}.{}", i + 1)
        };
        if let Some(PartType::Multipart(grand)) = msg.parts.get(id as usize).map(|p| &p.body) {
            number_children(msg, grand, &path, depth + 1, out);
        }
        out.insert(id, path);
    }
}

/// Parse "2.1.3" into section numbers.
pub fn parse_part(s: &str) -> Option<Vec<u32>> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    s.split('.')
        .map(|n| n.parse::<u32>().ok().filter(|n| *n > 0))
        .collect()
}

/// Undo a Content-Transfer-Encoding. 7bit, 8bit, binary and unknown
/// encodings come back unchanged.
pub fn decode(encoding: TransferEncoding, raw: &[u8]) -> Vec<u8> {
    match encoding {
        TransferEncoding::Base64 => decode_base64(raw),
        TransferEncoding::QuotedPrintable => decode_quoted_printable(raw),
        _ => raw.to_vec(),
    }
}

const LENIENT_B64: GeneralPurpose = GeneralPurpose::new(
    &base64::alphabet::STANDARD,
    GeneralPurposeConfig::new()
        .with_decode_padding_mode(DecodePaddingMode::Indifferent)
        .with_decode_allow_trailing_bits(true),
);

/// Base64 as found in mail: line breaks and other non-alphabet bytes are
/// skipped, and padding may end one run and start another (some senders
/// concatenate separately encoded chunks).
pub fn decode_base64(raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(raw.len() / 4 * 3);
    let mut run = Vec::with_capacity(raw.len().min(1 << 16));
    let flush = |run: &mut Vec<u8>, out: &mut Vec<u8>| {
        // A lone trailing character can't encode a byte.
        if run.len() % 4 == 1 {
            run.pop();
        }
        if !run.is_empty() {
            // The input is filtered to the alphabet and padding is optional,
            // so this cannot fail.
            let _ = LENIENT_B64.decode_vec(&run[..], out);
        }
        run.clear();
    };
    for &b in raw {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'+' | b'/' => run.push(b),
            b'=' => flush(&mut run, &mut out),
            _ => {}
        }
    }
    flush(&mut run, &mut out);
    out
}

fn hex(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'A'..=b'F' => Some(b - b'A' + 10),
        b'a'..=b'f' => Some(b - b'a' + 10),
        _ => None,
    }
}

/// Quoted-printable (RFC 2045 §6.7), lenient: a malformed `=` sequence is
/// kept literally, and trailing whitespace before a line break (transport
/// padding) is dropped.
pub fn decode_quoted_printable(raw: &[u8]) -> Vec<u8> {
    let at_line_end = |j: usize| {
        j == raw.len() || raw[j] == b'\n' || (raw[j] == b'\r' && raw.get(j + 1) == Some(&b'\n'))
    };
    let skip_ws = |mut j: usize| {
        while j < raw.len() && matches!(raw[j], b' ' | b'\t') {
            j += 1;
        }
        j
    };
    let mut out = Vec::with_capacity(raw.len());
    let mut i = 0;
    while i < raw.len() {
        match raw[i] {
            b'=' => {
                let j = skip_ws(i + 1);
                if at_line_end(j) {
                    // Soft line break.
                    i = match raw.get(j) {
                        None => j,
                        Some(b'\n') => j + 1,
                        Some(_) => j + 2,
                    };
                } else if let (Some(h), Some(l)) = (
                    raw.get(i + 1).copied().and_then(hex),
                    raw.get(i + 2).copied().and_then(hex),
                ) {
                    out.push(h << 4 | l);
                    i += 3;
                } else {
                    out.push(b'=');
                    i += 1;
                }
            }
            b' ' | b'\t' => {
                let j = skip_ws(i);
                if !at_line_end(j) {
                    out.extend_from_slice(&raw[i..j]);
                }
                i = j;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_imap::imap_proto::{AttributeValue, Response};
    use mail_parser::MessageParser;

    /// Parse the BODYSTRUCTURE out of a FETCH response line and list its leaves.
    fn leaves_of(bodystructure: &str) -> Vec<Leaf> {
        let line = format!("* 1 FETCH (UID 7 BODYSTRUCTURE {bodystructure})\r\n");
        let (rest, resp) = Response::parse(line.as_bytes()).expect("valid FETCH response");
        assert!(rest.is_empty());
        let Response::Fetch(_, attrs) = resp else { panic!("not a FETCH") };
        let bs = attrs
            .iter()
            .find_map(|a| match a {
                AttributeValue::BodyStructure(b) => Some(b),
                _ => None,
            })
            .expect("BODYSTRUCTURE present");
        leaves(bs)
    }

    fn attachment_parts(ls: &[Leaf]) -> Vec<&str> {
        ls.iter().filter(|l| l.is_attachment).map(|l| l.part.as_str()).collect()
    }

    /// Section numbers mail-parser's attachment list maps to (read-email's order).
    fn mail_parser_attachment_parts(raw: &str) -> Vec<String> {
        let msg = MessageParser::default().parse(raw.as_bytes()).unwrap();
        let nums = part_numbers(&msg);
        msg.attachments.iter().map(|id| nums[id].clone()).collect()
    }

    // A bank statement shaped like the real one: text body plus two xlsx files.
    const STATEMENT_BS: &str = r#"(("TEXT" "PLAIN" ("CHARSET" "utf-8") NIL NIL "7BIT" 20 1 NIL NIL NIL NIL)("APPLICATION" "VND.OPENXMLFORMATS-OFFICEDOCUMENT.SPREADSHEETML.SHEET" ("NAME" "CARD_EUR_004267_155839766.xlsx") NIL NIL "BASE64" 98000 NIL ("ATTACHMENT" ("FILENAME" "CARD_EUR_004267_155839766.xlsx")) NIL NIL)("APPLICATION" "VND.OPENXMLFORMATS-OFFICEDOCUMENT.SPREADSHEETML.SHEET" ("NAME" "CARD_EUR_803308_155734668.xlsx") NIL NIL "BASE64" 145600 NIL ("ATTACHMENT" ("FILENAME" "CARD_EUR_803308_155734668.xlsx")) NIL NIL) "MIXED" ("BOUNDARY" "b1") NIL NIL NIL)"#;

    const STATEMENT_RAW: &str = "From: bank@example.com\r\nTo: me@example.com\r\nSubject: Statement\r\nMIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=\"b1\"\r\n\r\n--b1\r\nContent-Type: text/plain; charset=utf-8\r\n\r\nYour statement.\r\n--b1\r\nContent-Type: application/vnd.openxmlformats-officedocument.spreadsheetml.sheet; name=\"CARD_EUR_004267_155839766.xlsx\"\r\nContent-Disposition: attachment; filename=\"CARD_EUR_004267_155839766.xlsx\"\r\nContent-Transfer-Encoding: base64\r\n\r\nUEsDBA==\r\n--b1\r\nContent-Type: application/vnd.openxmlformats-officedocument.spreadsheetml.sheet; name=\"CARD_EUR_803308_155734668.xlsx\"\r\nContent-Disposition: attachment; filename=\"CARD_EUR_803308_155734668.xlsx\"\r\nContent-Transfer-Encoding: base64\r\n\r\nUEsDBA==\r\n--b1--\r\n";

    #[test]
    fn statement_structure() {
        let ls = leaves_of(STATEMENT_BS);
        assert_eq!(ls.len(), 3);
        assert_eq!(attachment_parts(&ls), ["2", "3"]);
        assert_eq!(
            ls[1].mime_type,
            "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet"
        );
        assert_eq!(ls[1].encoding, TransferEncoding::Base64);
        assert_eq!(ls[1].octets, 98000);
        assert_eq!(mail_parser_attachment_parts(STATEMENT_RAW), ["2", "3"]);
    }

    #[test]
    fn nested_alternative_and_related() {
        // mixed( alternative( plain, related( html, image ) ), pdf, text/csv )
        let bs = r#"((("TEXT" "PLAIN" ("CHARSET" "utf-8") NIL NIL "QUOTED-PRINTABLE" 10 1 NIL NIL NIL NIL)(("TEXT" "HTML" ("CHARSET" "utf-8") NIL NIL "7BIT" 30 1 NIL NIL NIL NIL)("IMAGE" "PNG" ("NAME" "logo.png") "<logo>" NIL "BASE64" 100 NIL ("INLINE" ("FILENAME" "logo.png")) NIL NIL) "RELATED" ("BOUNDARY" "r") NIL NIL NIL) "ALTERNATIVE" ("BOUNDARY" "a") NIL NIL NIL)("APPLICATION" "PDF" ("NAME" "doc.pdf") NIL NIL "BASE64" 200 NIL ("ATTACHMENT" ("FILENAME" "doc.pdf")) NIL NIL)("TEXT" "CSV" ("NAME" "data.csv") NIL NIL "7BIT" 12 2 NIL ("ATTACHMENT" ("FILENAME" "data.csv")) NIL NIL) "MIXED" ("BOUNDARY" "m") NIL NIL NIL)"#;
        let ls = leaves_of(bs);
        let parts: Vec<_> = ls.iter().map(|l| l.part.as_str()).collect();
        assert_eq!(parts, ["1.1", "1.2.1", "1.2.2", "2", "3"]);
        assert_eq!(attachment_parts(&ls), ["1.2.2", "2", "3"]);

        let raw = "From: a@example.com\r\nSubject: x\r\nContent-Type: multipart/mixed; boundary=m\r\n\r\n\
--m\r\nContent-Type: multipart/alternative; boundary=a\r\n\r\n\
--a\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Transfer-Encoding: quoted-printable\r\n\r\nhello=21\r\n\
--a\r\nContent-Type: multipart/related; boundary=r\r\n\r\n\
--r\r\nContent-Type: text/html; charset=utf-8\r\n\r\n<p>hello</p>\r\n\
--r\r\nContent-Type: image/png; name=logo.png\r\nContent-ID: <logo>\r\nContent-Disposition: inline; filename=logo.png\r\nContent-Transfer-Encoding: base64\r\n\r\niVBORw==\r\n\
--r--\r\n\
--a--\r\n\
--m\r\nContent-Type: application/pdf; name=doc.pdf\r\nContent-Disposition: attachment; filename=doc.pdf\r\nContent-Transfer-Encoding: base64\r\n\r\nJVBERg==\r\n\
--m\r\nContent-Type: text/csv; name=data.csv\r\nContent-Disposition: attachment; filename=data.csv\r\n\r\na,b\r\n1,2\r\n\
--m--\r\n";
        assert_eq!(mail_parser_attachment_parts(raw), ["1.2.2", "2", "3"]);
    }

    #[test]
    fn text_attachments_and_inline_text() {
        // mixed( plain body, plain with filename (attachment), plain inline continuation )
        let bs = r#"(("TEXT" "PLAIN" NIL NIL NIL "7BIT" 5 1 NIL NIL NIL NIL)("TEXT" "PLAIN" ("NAME" "notes.txt") NIL NIL "7BIT" 5 1 NIL NIL NIL NIL)("TEXT" "PLAIN" NIL NIL NIL "7BIT" 5 1 NIL ("INLINE" NIL) NIL NIL) "MIXED" ("BOUNDARY" "m") NIL NIL NIL)"#;
        assert_eq!(attachment_parts(&leaves_of(bs)), ["2"]);
        let raw = "Subject: x\r\nContent-Type: multipart/mixed; boundary=m\r\n\r\n\
--m\r\nContent-Type: text/plain\r\n\r\nbody\r\n\
--m\r\nContent-Type: text/plain; name=notes.txt\r\n\r\nnotes\r\n\
--m\r\nContent-Type: text/plain\r\nContent-Disposition: inline\r\n\r\nmore\r\n\
--m--\r\n";
        assert_eq!(mail_parser_attachment_parts(raw), ["2"]);
    }

    #[test]
    fn single_part_messages() {
        // A message that is just a PDF: the attachment is section 1.
        let bs = r#"("APPLICATION" "PDF" ("NAME" "a.pdf") NIL NIL "BASE64" 400 NIL ("ATTACHMENT" ("FILENAME" "a.pdf")) NIL NIL)"#;
        let ls = leaves_of(bs);
        assert_eq!(attachment_parts(&ls), ["1"]);
        let raw = "Subject: x\r\nContent-Type: application/pdf; name=a.pdf\r\nContent-Disposition: attachment; filename=a.pdf\r\nContent-Transfer-Encoding: base64\r\n\r\nJVBERg==\r\n";
        assert_eq!(mail_parser_attachment_parts(raw), ["1"]);

        // Plain text only: no attachments.
        let bs = r#"("TEXT" "PLAIN" ("CHARSET" "us-ascii") NIL NIL NIL 12 1 NIL NIL NIL NIL)"#;
        let ls = leaves_of(bs);
        assert_eq!(ls[0].part, "1");
        assert_eq!(ls[0].encoding, TransferEncoding::SevenBit, "NIL encoding (iCloud) is 7bit");
        assert!(attachment_parts(&ls).is_empty());
    }

    #[test]
    fn forwarded_message_is_one_attachment() {
        let bs = r#"(("TEXT" "PLAIN" NIL NIL NIL "7BIT" 4 1 NIL NIL NIL NIL)("MESSAGE" "RFC822" NIL NIL NIL "7BIT" 300 ("Mon, 1 Jan 2026 10:00:00 +0000" "inner" NIL NIL NIL NIL NIL NIL NIL NIL) (("TEXT" "PLAIN" NIL NIL NIL "7BIT" 5 1 NIL NIL NIL NIL)("APPLICATION" "PDF" NIL NIL NIL "BASE64" 8 NIL ("ATTACHMENT" ("FILENAME" "in.pdf")) NIL NIL) "MIXED" ("BOUNDARY" "i") NIL NIL NIL) 10 NIL NIL NIL NIL) "MIXED" ("BOUNDARY" "m") NIL NIL NIL)"#;
        let ls = leaves_of(bs);
        assert_eq!(ls.len(), 2, "parts of the attached message are not listed");
        assert_eq!(attachment_parts(&ls), ["2"]);
        assert_eq!(ls[1].mime_type, "message/rfc822");
    }

    #[test]
    fn parses_part_numbers() {
        assert_eq!(parse_part("2"), Some(vec![2]));
        assert_eq!(parse_part(" 1.2.3 "), Some(vec![1, 2, 3]));
        assert_eq!(parse_part("0"), None);
        assert_eq!(parse_part("1..2"), None);
        assert_eq!(parse_part("1.x"), None);
        assert_eq!(parse_part(""), None);
    }

    #[test]
    fn base64_decoding() {
        assert_eq!(decode_base64(b"aGVsbG8gd29ybGQ="), b"hello world");
        assert_eq!(decode_base64(b"aGVs\r\nbG8g\r\nd29y\r\nbGQ=\r\n"), b"hello world");
        // Missing padding and stray whitespace.
        assert_eq!(decode_base64(b" aGVsbG8gd29ybGQ \t"), b"hello world");
        // Two separately padded chunks.
        assert_eq!(decode_base64(b"aGk=aGk="), b"hihi");
        // Binary round trip at every length mod 3, MIME line-wrapped.
        let data: Vec<u8> = (0..=255u8).cycle().take(1000).collect();
        for n in [0, 1, 2, 3, 57, 58, 59, 1000] {
            let enc = base64::engine::general_purpose::STANDARD.encode(&data[..n]);
            let wrapped: String = enc
                .as_bytes()
                .chunks(76)
                .map(|c| format!("{}\r\n", std::str::from_utf8(c).unwrap()))
                .collect();
            assert_eq!(decode(TransferEncoding::Base64, wrapped.as_bytes()), &data[..n]);
        }
    }

    #[test]
    fn quoted_printable_decoding() {
        assert_eq!(decode_quoted_printable(b"caf=C3=A9"), "café".as_bytes());
        // Soft line breaks, with CRLF, LF and trailing whitespace after '='.
        assert_eq!(decode_quoted_printable(b"long =\r\nline=\nend= \r\n!"), b"long lineend!");
        // Hard line breaks are kept; trailing transport padding is dropped.
        assert_eq!(decode_quoted_printable(b"a  \r\nb\t\r\nc"), b"a\r\nb\r\nc");
        // Malformed sequences survive literally; lowercase hex is accepted.
        assert_eq!(decode_quoted_printable(b"x=ZZ=3d=4"), b"x=ZZ==4");
        assert_eq!(decode_quoted_printable(b"tail="), b"tail");
    }

    #[test]
    fn identity_encodings() {
        for e in [
            TransferEncoding::SevenBit,
            TransferEncoding::EightBit,
            TransferEncoding::Binary,
            TransferEncoding::Other,
        ] {
            assert_eq!(decode(e, b"a=3D\r\nb"), b"a=3D\r\nb");
        }
    }

    #[test]
    fn size_estimate_is_a_lower_bound() {
        let data = vec![0x5au8; 100_000];
        let enc = base64::engine::general_purpose::STANDARD.encode(&data);
        let wrapped: String = enc
            .as_bytes()
            .chunks(76)
            .map(|c| format!("{}\r\n", std::str::from_utf8(c).unwrap()))
            .collect();
        let est = TransferEncoding::Base64.min_decoded_size(wrapped.len() as u32);
        assert!(est <= data.len() && est > data.len() * 9 / 10, "{est}");
    }
}
