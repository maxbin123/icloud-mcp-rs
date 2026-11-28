//! vCard 3.0/4.0 parsing and vCard 3.0 generation (the version iCloud stores).

use std::collections::HashMap;

use schemars::JsonSchema;
use serde::Serialize;

use crate::contentline::{ContentLine, escape_text, parse_line, serialize, split_structured, unfold};

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct Labeled {
    pub label: String,
    pub value: String,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct Contact {
    pub display_name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub first_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub nickname: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub organization: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub emails: Vec<Labeled>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub phones: Vec<Labeled>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub addresses: Vec<Labeled>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub urls: Vec<Labeled>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub birthday: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub notes: Option<String>,
    /// Handle to pass as `contactUrl`.
    pub url: String,
    pub uid: String,
}

/// Turn Apple's `_$!<Mobile>!$_` label convention into `Mobile`.
fn clean_label(label: &str) -> String {
    label
        .trim()
        .trim_start_matches("_$!<")
        .trim_end_matches(">!$_")
        .to_string()
}

fn label_for(cl: &ContentLine, group_labels: &HashMap<String, String>) -> String {
    if let Some(label) = cl.group.as_ref().and_then(|g| group_labels.get(&g.to_ascii_lowercase()))
    {
        return label.clone();
    }
    cl.param_values("TYPE")
        .flat_map(|t| t.split(','))
        .map(|t| t.trim().to_ascii_lowercase())
        .find(|t| !matches!(t.as_str(), "internet" | "pref" | "voice" | "x400" | ""))
        .unwrap_or_else(|| "other".to_string())
}

fn non_empty(s: String) -> Option<String> {
    let t = s.trim();
    (!t.is_empty()).then(|| t.to_string())
}

/// Parse one vCard. Returns `None` for contact groups (iCloud stores those
/// as vCards with `X-ADDRESSBOOKSERVER-KIND:group`) and unnamed cards.
pub fn parse_vcard(text: &str, url: &str) -> Option<Contact> {
    let lines: Vec<ContentLine> = unfold(text).iter().filter_map(|l| parse_line(l)).collect();

    let group_labels: HashMap<String, String> = lines
        .iter()
        .filter(|l| l.name == "X-ABLABEL")
        .filter_map(|l| Some((l.group.as_ref()?.to_ascii_lowercase(), clean_label(&l.text()))))
        .collect();

    let mut c = Contact {
        display_name: String::new(),
        first_name: None,
        last_name: None,
        nickname: None,
        organization: None,
        title: None,
        emails: Vec::new(),
        phones: Vec::new(),
        addresses: Vec::new(),
        urls: Vec::new(),
        birthday: None,
        notes: None,
        url: url.to_string(),
        uid: String::new(),
    };

    for l in &lines {
        match l.name.as_str() {
            "X-ADDRESSBOOKSERVER-KIND" | "KIND" if l.value.trim().eq_ignore_ascii_case("group") => {
                return None;
            }
            "UID" => c.uid = l.text(),
            "FN" => c.display_name = l.text().trim().to_string(),
            "N" => {
                let parts = split_structured(&l.value);
                c.last_name = parts.first().cloned().and_then(non_empty);
                c.first_name = parts.get(1).cloned().and_then(non_empty);
            }
            "NICKNAME" => c.nickname = non_empty(l.text()),
            "ORG" => {
                let parts: Vec<String> = split_structured(&l.value)
                    .into_iter()
                    .filter(|p| !p.trim().is_empty())
                    .collect();
                c.organization = non_empty(parts.join(", "));
            }
            "TITLE" => c.title = non_empty(l.text()),
            "NOTE" => c.notes = non_empty(l.text()),
            "BDAY" => c.birthday = non_empty(l.text()),
            "EMAIL" | "TEL" | "URL" => {
                let Some(value) = non_empty(l.text()) else { continue };
                let value = value
                    .strip_prefix("tel:")
                    .map(str::to_string)
                    .unwrap_or(value);
                let entry = Labeled {
                    label: label_for(l, &group_labels),
                    value,
                };
                match l.name.as_str() {
                    "EMAIL" => c.emails.push(entry),
                    "TEL" => c.phones.push(entry),
                    _ => c.urls.push(entry),
                }
            }
            "ADR" => {
                // pobox; extended; street; locality; region; postal code; country
                let parts: Vec<String> = split_structured(&l.value)
                    .into_iter()
                    .map(|p| p.replace('\n', ", ").trim().to_string())
                    .filter(|p| !p.is_empty())
                    .collect();
                if !parts.is_empty() {
                    c.addresses.push(Labeled {
                        label: label_for(l, &group_labels),
                        value: parts.join(", "),
                    });
                }
            }
            _ => {}
        }
    }

    if c.display_name.is_empty() {
        let name = [c.first_name.as_deref(), c.last_name.as_deref()]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(" ");
        c.display_name = non_empty(name)
            .or_else(|| c.organization.clone())
            .or_else(|| c.emails.first().map(|e| e.value.clone()))
            .or_else(|| c.phones.first().map(|p| p.value.clone()))?;
    }
    Some(c)
}

fn clean(s: Option<&str>) -> Option<&str> {
    s.map(str::trim).filter(|s| !s.is_empty())
}

#[derive(Debug, Default)]
pub struct NewContact<'a> {
    pub display_name: Option<&'a str>,
    pub first_name: Option<&'a str>,
    pub last_name: Option<&'a str>,
    pub email: Option<&'a str>,
    pub phone: Option<&'a str>,
    pub organization: Option<&'a str>,
    pub title: Option<&'a str>,
    pub notes: Option<&'a str>,
}

impl NewContact<'_> {
    /// The FN to write, or `None` if nothing identifies the contact.
    pub fn formatted_name(&self) -> Option<String> {
        clean(self.display_name)
            .map(str::to_string)
            .or_else(|| {
                let joined = [clean(self.first_name), clean(self.last_name)]
                    .into_iter()
                    .flatten()
                    .collect::<Vec<_>>()
                    .join(" ");
                (!joined.is_empty()).then_some(joined)
            })
            .or_else(|| clean(self.organization).map(str::to_string))
    }
}

pub fn build_vcard(uid: &str, c: &NewContact) -> Option<String> {
    let fname = c.formatted_name()?;
    let company_only =
        clean(c.first_name).is_none() && clean(c.last_name).is_none() && clean(c.display_name).is_none();

    let mut lines = vec![
        "BEGIN:VCARD".to_string(),
        "VERSION:3.0".to_string(),
        concat!("PRODID:-//icloud-mcp//", env!("CARGO_PKG_VERSION"), "//EN").to_string(),
        format!("UID:{uid}"),
        format!("FN:{}", escape_text(&fname)),
        format!(
            "N:{};{};;;",
            escape_text(clean(c.last_name).unwrap_or("")),
            escape_text(clean(c.first_name).unwrap_or(""))
        ),
    ];
    if let Some(org) = clean(c.organization) {
        lines.push(format!("ORG:{};", escape_text(org)));
        if company_only {
            lines.push("X-ABShowAs:COMPANY".to_string());
        }
    }
    if let Some(t) = clean(c.title) {
        lines.push(format!("TITLE:{}", escape_text(t)));
    }
    if let Some(e) = clean(c.email) {
        lines.push(format!("EMAIL;TYPE=INTERNET;TYPE=HOME:{}", escape_text(e)));
    }
    if let Some(p) = clean(c.phone) {
        lines.push(format!("TEL;TYPE=CELL;TYPE=VOICE:{}", escape_text(p)));
    }
    if let Some(n) = clean(c.notes) {
        lines.push(format!("NOTE:{}", escape_text(n)));
    }
    lines.push("END:VCARD".to_string());
    Some(serialize(&lines))
}

#[cfg(test)]
mod tests {
    use super::*;

    const APPLE_CARD: &str = "BEGIN:VCARD\r\nVERSION:3.0\r\nPRODID:-//Apple Inc.//iOS 18//EN\r\n\
N:Doe;Jane;;;\r\nFN:Jane Doe\r\nORG:Acme\\, Inc.;Research;\r\nTITLE:Engineer\r\n\
item1.EMAIL;type=INTERNET;type=pref:jane@example.com\r\nitem1.X-ABLabel:_$!<Other>!$_\r\n\
EMAIL;type=INTERNET;type=WORK:jane@acme.example\r\n\
TEL;type=CELL;type=VOICE;type=pref:+34 600 11 22 33\r\n\
item2.ADR;type=HOME:;;Calle Mayor 1;Madrid;;28013;Spain\r\nitem2.X-ABLabel:casa\r\n\
NOTE:Met at\\nconference\r\nBDAY:1990-04-01\r\nUID:ABC-123\r\nEND:VCARD\r\n";

    #[test]
    fn parses_apple_vcard() {
        let c = parse_vcard(APPLE_CARD, "https://x.icloud.com/card/abc.vcf").unwrap();
        assert_eq!(c.display_name, "Jane Doe");
        assert_eq!(c.first_name.as_deref(), Some("Jane"));
        assert_eq!(c.last_name.as_deref(), Some("Doe"));
        assert_eq!(c.organization.as_deref(), Some("Acme, Inc., Research"));
        assert_eq!(c.emails[0].label, "Other");
        assert_eq!(c.emails[1].label, "work");
        assert_eq!(c.phones[0].label, "cell");
        assert_eq!(c.phones[0].value, "+34 600 11 22 33");
        assert_eq!(c.addresses[0].label, "casa");
        assert_eq!(c.addresses[0].value, "Calle Mayor 1, Madrid, 28013, Spain");
        assert_eq!(c.notes.as_deref(), Some("Met at\nconference"));
        assert_eq!(c.uid, "ABC-123");
    }

    #[test]
    fn skips_groups() {
        let g = "BEGIN:VCARD\r\nVERSION:3.0\r\nFN:Family\r\nX-ADDRESSBOOKSERVER-KIND:group\r\nEND:VCARD\r\n";
        assert!(parse_vcard(g, "u").is_none());
    }

    #[test]
    fn build_round_trips() {
        let new = NewContact {
            first_name: Some("Ana"),
            last_name: Some("García; Jr"),
            email: Some("ana@example.com"),
            phone: Some("+1 555 0100"),
            organization: Some("Acme"),
            notes: Some("line1\nline2"),
            ..Default::default()
        };
        let card = build_vcard("U1", &new).unwrap();
        let c = parse_vcard(&card, "u").unwrap();
        assert_eq!(c.display_name, "Ana García; Jr");
        assert_eq!(c.last_name.as_deref(), Some("García; Jr"));
        assert_eq!(c.emails[0].value, "ana@example.com");
        assert_eq!(c.phones[0].value, "+1 555 0100");
        assert_eq!(c.notes.as_deref(), Some("line1\nline2"));
        assert!(!card.contains("X-ABShowAs"));
    }

    #[test]
    fn company_only_contact() {
        let new = NewContact {
            organization: Some("Acme"),
            ..Default::default()
        };
        let card = build_vcard("U2", &new).unwrap();
        assert!(card.contains("X-ABShowAs:COMPANY"));
        assert!(build_vcard("U3", &NewContact::default()).is_none());
    }
}
