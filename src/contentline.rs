//! The content-line syntax shared by iCalendar (RFC 5545) and vCard
//! (RFC 6350): line folding, `GROUP.NAME;PARAM=a,b:value`, and text escaping.

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContentLine {
    /// vCard property group, e.g. `item1` in `item1.EMAIL:...`.
    pub group: Option<String>,
    /// Upper-cased property name.
    pub name: String,
    /// Upper-cased parameter names with their (unquoted) values.
    pub params: Vec<(String, Vec<String>)>,
    /// Raw value, still escaped.
    pub value: String,
}

impl ContentLine {
    pub fn param(&self, name: &str) -> Option<&str> {
        self.params
            .iter()
            .find(|(n, _)| n == name)
            .and_then(|(_, v)| v.first())
            .map(String::as_str)
    }

    /// All values of every occurrence of a parameter (TYPE may repeat).
    pub fn param_values(&self, name: &str) -> impl Iterator<Item = &str> {
        self.params
            .iter()
            .filter(move |(n, _)| n == name)
            .flat_map(|(_, v)| v.iter().map(String::as_str))
    }

    pub fn text(&self) -> String {
        unescape_text(&self.value)
    }
}

/// Split into logical lines, joining folded continuations.
pub fn unfold(text: &str) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    for raw in text.split('\n') {
        let raw = raw.strip_suffix('\r').unwrap_or(raw);
        if let Some(cont) = raw.strip_prefix([' ', '\t']) {
            if let Some(last) = lines.last_mut() {
                last.push_str(cont);
                continue;
            }
        }
        if !raw.is_empty() {
            lines.push(raw.to_string());
        }
    }
    lines
}

pub fn parse_line(line: &str) -> Option<ContentLine> {
    // The name/params part ends at the first ':' outside double quotes.
    let mut in_quotes = false;
    let mut colon = None;
    for (i, c) in line.char_indices() {
        match c {
            '"' => in_quotes = !in_quotes,
            ':' if !in_quotes => {
                colon = Some(i);
                break;
            }
            _ => {}
        }
    }
    let colon = colon?;
    let (head, value) = (&line[..colon], &line[colon + 1..]);

    let mut parts = split_unquoted(head, ';').into_iter();
    let full_name = parts.next()?.trim().to_string();
    if full_name.is_empty() {
        return None;
    }
    let (group, name) = match full_name.rsplit_once('.') {
        Some((g, n)) => (Some(g.to_string()), n.to_ascii_uppercase()),
        None => (None, full_name.to_ascii_uppercase()),
    };

    let params = parts
        .map(|p| match p.split_once('=') {
            Some((k, v)) => (
                k.trim().to_ascii_uppercase(),
                split_unquoted(v, ',')
                    .into_iter()
                    .map(|s| s.trim().trim_matches('"').to_string())
                    .collect(),
            ),
            // vCard 2.1 shorthand: `TEL;CELL:...` means TYPE=CELL.
            None => ("TYPE".to_string(), vec![p.trim().to_string()]),
        })
        .collect();

    Some(ContentLine {
        group,
        name,
        params,
        value: value.to_string(),
    })
}

fn split_unquoted(s: &str, sep: char) -> Vec<&str> {
    let mut out = Vec::new();
    let mut in_quotes = false;
    let mut start = 0;
    for (i, c) in s.char_indices() {
        if c == '"' {
            in_quotes = !in_quotes;
        } else if c == sep && !in_quotes {
            out.push(&s[start..i]);
            start = i + c.len_utf8();
        }
    }
    out.push(&s[start..]);
    out
}

/// Split a structured value (`N`, `ADR`, `ORG`) on unescaped `;`.
pub fn split_structured(value: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut chars = value.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => {
                cur.push('\\');
                if let Some(n) = chars.next() {
                    cur.push(n);
                }
            }
            ';' => out.push(unescape_text(&std::mem::take(&mut cur))),
            _ => cur.push(c),
        }
    }
    out.push(unescape_text(&cur));
    out
}

pub fn unescape_text(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('n' | 'N') => out.push('\n'),
                Some(other) => out.push(other),
                None => out.push('\\'),
            }
        } else {
            out.push(c);
        }
    }
    out
}

pub fn escape_text(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            ';' => out.push_str("\\;"),
            ',' => out.push_str("\\,"),
            '\n' => out.push_str("\\n"),
            '\r' => {}
            _ => out.push(c),
        }
    }
    out
}

/// Fold a logical line at 75 octets without splitting a UTF-8 sequence.
pub fn fold(line: &str) -> String {
    const LIMIT: usize = 75;
    if line.len() <= LIMIT {
        return line.to_string();
    }
    let mut out = String::with_capacity(line.len() + line.len() / LIMIT * 3);
    let mut width = 0;
    for c in line.chars() {
        let len = c.len_utf8();
        if width + len > LIMIT {
            out.push_str("\r\n ");
            width = 1;
        }
        out.push(c);
        width += len;
    }
    out
}

/// Fold and join logical lines into a CRLF-terminated document.
pub fn serialize(lines: &[String]) -> String {
    let mut out = String::new();
    for line in lines {
        out.push_str(&fold(line));
        out.push_str("\r\n");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unfolds_and_parses() {
        let text = "BEGIN:VCARD\r\nitem1.EMAIL;type=INTERNET;type=pref:a@\r\n b.com\r\nEND:VCARD\r\n";
        let lines = unfold(text);
        assert_eq!(lines.len(), 3);
        let line = parse_line(&lines[1]).unwrap();
        assert_eq!(line.group.as_deref(), Some("item1"));
        assert_eq!(line.name, "EMAIL");
        assert_eq!(line.value, "a@b.com");
        assert_eq!(line.param_values("TYPE").collect::<Vec<_>>(), ["INTERNET", "pref"]);
    }

    #[test]
    fn quoted_params_can_hold_colons() {
        let line =
            parse_line("ATTENDEE;CN=\"Doe, John: CEO\";PARTSTAT=ACCEPTED:mailto:j@x.com").unwrap();
        assert_eq!(line.param("CN"), Some("Doe, John: CEO"));
        assert_eq!(line.value, "mailto:j@x.com");
    }

    #[test]
    fn escape_round_trip() {
        let s = "a, b; c\\d\nnext";
        assert_eq!(unescape_text(&escape_text(s)), s);
        assert_eq!(split_structured("Doe;John\\;Jr;;;"), ["Doe", "John;Jr", "", "", ""]);
    }

    #[test]
    fn folds_utf8_safely() {
        let line = format!("SUMMARY:{}", "é".repeat(60));
        let folded = fold(&line);
        for part in folded.split("\r\n") {
            assert!(part.len() <= 75);
        }
        assert_eq!(unfold(&folded)[0], line);
    }
}
