//! Just enough iCalendar (RFC 5545) to list, create and edit events.

use chrono::{DateTime, Duration, NaiveDate, NaiveDateTime, Utc};
use chrono_tz::Tz;

use crate::contentline::{ContentLine, escape_text, parse_line, serialize, unfold};
use crate::error::{Error, Result};
use crate::util::{TimeInput, localize};

/// The direct properties of one VEVENT (nested VALARM properties excluded).
#[derive(Debug, Clone)]
pub struct VEvent {
    pub props: Vec<ContentLine>,
}

impl VEvent {
    pub fn get(&self, name: &str) -> Option<&ContentLine> {
        self.props.iter().find(|p| p.name == name)
    }

    pub fn all<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a ContentLine> {
        self.props.iter().filter(move |p| p.name == name)
    }

    pub fn text(&self, name: &str) -> Option<String> {
        self.get(name).map(ContentLine::text).filter(|s| !s.is_empty())
    }
}

/// Every VEVENT that sits directly under VCALENDAR.
pub fn parse_vevents(ics: &str) -> Vec<VEvent> {
    let mut events = Vec::new();
    let mut stack: Vec<String> = Vec::new();
    let mut current: Option<VEvent> = None;
    for line in unfold(ics) {
        let Some(cl) = parse_line(&line) else { continue };
        match cl.name.as_str() {
            "BEGIN" => {
                let comp = cl.value.trim().to_ascii_uppercase();
                if comp == "VEVENT" && stack.len() == 1 {
                    current = Some(VEvent { props: Vec::new() });
                }
                stack.push(comp);
            }
            "END" => {
                let comp = stack.pop();
                if comp.as_deref() == Some("VEVENT") && stack.len() == 1 {
                    events.extend(current.take());
                }
            }
            _ => {
                if stack.len() == 2 && stack[1] == "VEVENT" {
                    if let Some(ev) = current.as_mut() {
                        ev.props.push(cl);
                    }
                }
            }
        }
    }
    events
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventTime {
    Date(NaiveDate),
    Instant(DateTime<Utc>),
}

impl EventTime {
    /// The instant this time refers to; dates mean local midnight in `tz`.
    pub fn instant(self, tz: Tz) -> DateTime<Utc> {
        match self {
            EventTime::Instant(dt) => dt,
            EventTime::Date(d) => localize(d.and_hms_opt(0, 0, 0).expect("midnight"), tz)
                .with_timezone(&Utc),
        }
    }

    fn add(self, d: Duration) -> EventTime {
        match self {
            EventTime::Instant(dt) => EventTime::Instant(dt + d),
            EventTime::Date(date) => EventTime::Date(date + Duration::days(d.num_days())),
        }
    }
}

impl From<TimeInput> for EventTime {
    fn from(t: TimeInput) -> Self {
        match t {
            TimeInput::Date(d) => EventTime::Date(d),
            TimeInput::Instant(i) => EventTime::Instant(i),
        }
    }
}

/// Resolve a TZID to a zone, tolerating vendor prefixes such as
/// `/freeassociation.sourceforge.net/Tzfile/Europe/Madrid`.
fn resolve_tzid(tzid: &str) -> Option<Tz> {
    let tzid = tzid.trim().trim_matches('"');
    if let Ok(tz) = tzid.parse() {
        return Some(tz);
    }
    let parts: Vec<&str> = tzid.split('/').filter(|p| !p.is_empty()).collect();
    (1..parts.len()).find_map(|i| parts[i..].join("/").parse().ok())
}

/// Parse a DTSTART/DTEND/RECURRENCE-ID style property.
pub fn parse_time(cl: &ContentLine, tz: Tz) -> Option<EventTime> {
    let v = cl.value.trim();
    if cl.param("VALUE").is_some_and(|p| p.eq_ignore_ascii_case("DATE")) || v.len() == 8 {
        return NaiveDate::parse_from_str(v, "%Y%m%d").ok().map(EventTime::Date);
    }
    if let Some(utc) = v.strip_suffix('Z') {
        let naive = NaiveDateTime::parse_from_str(utc, "%Y%m%dT%H%M%S").ok()?;
        return Some(EventTime::Instant(naive.and_utc()));
    }
    let naive = NaiveDateTime::parse_from_str(v, "%Y%m%dT%H%M%S").ok()?;
    let zone = cl.param("TZID").and_then(resolve_tzid).unwrap_or(tz);
    Some(EventTime::Instant(localize(naive, zone).with_timezone(&Utc)))
}

/// Parse an RFC 5545 duration such as `PT1H30M`, `P1D` or `-P1W`.
pub fn parse_duration(s: &str) -> Option<Duration> {
    let s = s.trim();
    let (neg, s) = match s.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, s.strip_prefix('+').unwrap_or(s)),
    };
    let s = s.strip_prefix('P')?;
    let mut total = Duration::zero();
    let mut num = String::new();
    for c in s.chars() {
        match c {
            '0'..='9' => num.push(c),
            'T' => {}
            'W' | 'D' | 'H' | 'M' | 'S' => {
                let n: i64 = num.parse().ok()?;
                num.clear();
                total += match c {
                    'W' => Duration::weeks(n),
                    'D' => Duration::days(n),
                    'H' => Duration::hours(n),
                    'M' => Duration::minutes(n),
                    _ => Duration::seconds(n),
                };
            }
            _ => return None,
        }
    }
    Some(if neg { -total } else { total })
}

/// Start and end of a VEVENT, deriving the end when DTEND is absent.
pub fn event_span(ev: &VEvent, tz: Tz) -> Option<(EventTime, EventTime)> {
    let start = parse_time(ev.get("DTSTART")?, tz)?;
    let end = ev
        .get("DTEND")
        .and_then(|p| parse_time(p, tz))
        .or_else(|| {
            ev.get("DURATION")
                .and_then(|d| parse_duration(&d.value))
                .map(|d| start.add(d))
        })
        .unwrap_or(match start {
            // RFC 5545 §3.6.1: a date start with no end lasts one day.
            EventTime::Date(d) => EventTime::Date(d + Duration::days(1)),
            EventTime::Instant(_) => start,
        });
    Some((start, end))
}

pub fn fmt_utc(dt: DateTime<Utc>) -> String {
    dt.format("%Y%m%dT%H%M%SZ").to_string()
}

fn time_line(name: &str, t: EventTime) -> String {
    match t {
        EventTime::Date(d) => format!("{name};VALUE=DATE:{}", d.format("%Y%m%d")),
        EventTime::Instant(dt) => format!("{name}:{}", fmt_utc(dt)),
    }
}

pub struct NewEvent<'a> {
    pub uid: &'a str,
    pub summary: &'a str,
    pub start: EventTime,
    pub end: EventTime,
    pub description: Option<&'a str>,
    pub location: Option<&'a str>,
}

pub fn build_event(ev: &NewEvent) -> String {
    let now = fmt_utc(Utc::now());
    let mut lines = vec![
        "BEGIN:VCALENDAR".to_string(),
        "VERSION:2.0".to_string(),
        concat!("PRODID:-//icloud-mcp//", env!("CARGO_PKG_VERSION"), "//EN").to_string(),
        "CALSCALE:GREGORIAN".to_string(),
        "BEGIN:VEVENT".to_string(),
        format!("UID:{}", ev.uid),
        format!("DTSTAMP:{now}"),
        format!("CREATED:{now}"),
        format!("LAST-MODIFIED:{now}"),
        time_line("DTSTART", ev.start),
        time_line("DTEND", ev.end),
        format!("SUMMARY:{}", escape_text(ev.summary)),
        "SEQUENCE:0".to_string(),
    ];
    if let Some(d) = ev.description.filter(|d| !d.is_empty()) {
        lines.push(format!("DESCRIPTION:{}", escape_text(d)));
    }
    if let Some(l) = ev.location.filter(|l| !l.is_empty()) {
        lines.push(format!("LOCATION:{}", escape_text(l)));
    }
    lines.push("END:VEVENT".to_string());
    lines.push("END:VCALENDAR".to_string());
    serialize(&lines)
}

/// Fields to change on an existing event; `None` leaves a field alone and an
/// empty description or location removes it.
#[derive(Debug, Default)]
pub struct EventChanges {
    pub summary: Option<String>,
    pub description: Option<String>,
    pub location: Option<String>,
    pub start: Option<EventTime>,
    pub end: Option<EventTime>,
}

/// Work out the new (start, end) pair. Moving only the start keeps the
/// event's duration; dates and date-times can't be mixed.
pub fn resolve_new_span(
    old: (EventTime, EventTime),
    start: Option<EventTime>,
    end: Option<EventTime>,
    tz: Tz,
) -> Result<(EventTime, EventTime)> {
    let (old_start, old_end) = old;
    let (start, end) = match (start, end) {
        (Some(s), Some(e)) => (s, e),
        (None, Some(e)) => (old_start, e),
        (Some(s), None) => {
            let end = match (s, old_start, old_end) {
                (EventTime::Date(d), EventTime::Date(os), EventTime::Date(oe)) => {
                    EventTime::Date(d + (oe - os))
                }
                (EventTime::Date(d), _, _) => EventTime::Date(d + Duration::days(1)),
                (EventTime::Instant(i), EventTime::Instant(os), EventTime::Instant(oe)) => {
                    EventTime::Instant(i + (oe - os))
                }
                (EventTime::Instant(i), _, _) => EventTime::Instant(i + Duration::hours(1)),
            };
            (s, end)
        }
        (None, None) => return Ok(old),
    };
    let same_kind = matches!(
        (start, end),
        (EventTime::Date(_), EventTime::Date(_)) | (EventTime::Instant(_), EventTime::Instant(_))
    );
    if !same_kind {
        return Err(Error::invalid(
            "start and end must both be dates (all-day) or both be date-times; pass both to \
             switch an event between all-day and timed",
        ));
    }
    if end.instant(tz) < start.instant(tz) {
        return Err(Error::invalid("end must not be before start"));
    }
    Ok((start, end))
}

/// Rewrite selected properties of the master VEVENT, leaving everything else
/// (RRULE, EXDATE, ATTENDEE, VALARM, X- properties, overrides) untouched.
pub fn apply_changes(ics: &str, changes: &EventChanges, tz: Tz) -> Result<String> {
    let lines = unfold(ics);

    // Locate the master VEVENT: the first one without RECURRENCE-ID.
    let mut blocks: Vec<(usize, usize, bool)> = Vec::new();
    let mut depth = 0usize;
    let mut open: Option<(usize, bool)> = None;
    for (i, line) in lines.iter().enumerate() {
        let Some(cl) = parse_line(line) else { continue };
        match cl.name.as_str() {
            "BEGIN" => {
                depth += 1;
                if depth == 2 && cl.value.trim().eq_ignore_ascii_case("VEVENT") {
                    open = Some((i, false));
                }
            }
            "END" => {
                if depth == 2 {
                    if let Some((start, has_rid)) = open.take() {
                        blocks.push((start, i, has_rid));
                    }
                }
                depth = depth.saturating_sub(1);
            }
            "RECURRENCE-ID" if depth == 2 => {
                if let Some(o) = open.as_mut() {
                    o.1 = true;
                }
            }
            _ => {}
        }
    }
    let (begin, end, _) = blocks
        .iter()
        .copied()
        .find(|b| !b.2)
        .or_else(|| blocks.first().copied())
        .ok_or_else(|| Error::Dav("the calendar object contains no VEVENT".into()))?;

    let master = parse_vevents(&serialize(&lines))
        .into_iter()
        .find(|e| e.get("RECURRENCE-ID").is_none())
        .ok_or_else(|| Error::Dav("the calendar object contains no master VEVENT".into()))?;

    let mut replace: Vec<(&str, Option<String>)> = Vec::new();
    if let Some(s) = &changes.summary {
        replace.push(("SUMMARY", Some(format!("SUMMARY:{}", escape_text(s)))));
    }
    for (name, value) in [
        ("DESCRIPTION", &changes.description),
        ("LOCATION", &changes.location),
    ] {
        if let Some(v) = value {
            let line = (!v.is_empty()).then(|| format!("{name}:{}", escape_text(v)));
            replace.push((name, line));
        }
    }
    if changes.start.is_some() || changes.end.is_some() {
        let old = event_span(&master, tz)
            .ok_or_else(|| Error::Dav("the event has no readable DTSTART".into()))?;
        let (s, e) = resolve_new_span(old, changes.start, changes.end, tz)?;
        replace.push(("DTSTART", Some(time_line("DTSTART", s))));
        replace.push(("DTEND", Some(time_line("DTEND", e))));
        replace.push(("DURATION", None));
    }
    let sequence = master
        .get("SEQUENCE")
        .and_then(|s| s.value.trim().parse::<i64>().ok())
        .unwrap_or(0)
        + 1;
    let now = fmt_utc(Utc::now());
    replace.push(("SEQUENCE", Some(format!("SEQUENCE:{sequence}"))));
    replace.push(("DTSTAMP", Some(format!("DTSTAMP:{now}"))));
    replace.push(("LAST-MODIFIED", Some(format!("LAST-MODIFIED:{now}"))));

    // Rebuild the master block: drop replaced properties at VEVENT level
    // (not inside VALARM), and put the new ones first, since RFC 5545 wants
    // event properties ahead of sub-components.
    let mut new_block: Vec<String> = vec![lines[begin].clone()];
    new_block.extend(replace.iter().filter_map(|(_, l)| l.clone()));
    let mut nested = 0usize;
    for line in &lines[begin + 1..end] {
        let cl = parse_line(line);
        let name = cl.as_ref().map(|c| c.name.as_str()).unwrap_or("");
        match name {
            "BEGIN" => nested += 1,
            "END" => nested = nested.saturating_sub(1),
            _ => {}
        }
        if nested == 0 && name != "END" && replace.iter().any(|(n, _)| *n == name) {
            continue;
        }
        new_block.push(line.clone());
    }
    new_block.push(lines[end].clone());

    let mut out: Vec<String> = lines[..begin].to_vec();
    out.extend(new_block);
    out.extend_from_slice(&lines[end + 1..]);
    Ok(serialize(&out))
}

#[cfg(test)]
mod tests {
    use super::*;

    const RECURRING: &str = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:test\r\n\
BEGIN:VTIMEZONE\r\nTZID:Europe/Madrid\r\nBEGIN:STANDARD\r\nDTSTART:19701025T030000\r\n\
TZOFFSETFROM:+0200\r\nTZOFFSETTO:+0100\r\nEND:STANDARD\r\nEND:VTIMEZONE\r\n\
BEGIN:VEVENT\r\nUID:abc\r\nDTSTART;TZID=Europe/Madrid:20260112T100000\r\n\
DTEND;TZID=Europe/Madrid:20260112T110000\r\nRRULE:FREQ=WEEKLY;BYDAY=MO\r\n\
SUMMARY:Standup\r\nATTENDEE;CN=\"Ann\";PARTSTAT=ACCEPTED:mailto:ann@example.com\r\n\
SEQUENCE:3\r\nBEGIN:VALARM\r\nACTION:DISPLAY\r\nDESCRIPTION:Reminder\r\n\
TRIGGER:-PT15M\r\nEND:VALARM\r\nEND:VEVENT\r\n\
BEGIN:VEVENT\r\nUID:abc\r\nRECURRENCE-ID;TZID=Europe/Madrid:20260119T100000\r\n\
DTSTART;TZID=Europe/Madrid:20260119T120000\r\nDTEND;TZID=Europe/Madrid:20260119T130000\r\n\
SUMMARY:Standup (moved)\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";

    fn madrid() -> Tz {
        "Europe/Madrid".parse().unwrap()
    }

    #[test]
    fn parses_events_with_tzid_and_overrides() {
        let evs = parse_vevents(RECURRING);
        assert_eq!(evs.len(), 2);
        let (s, e) = event_span(&evs[0], madrid()).unwrap();
        assert_eq!(s, EventTime::Instant("2026-01-12T09:00:00Z".parse().unwrap()));
        assert_eq!(e, EventTime::Instant("2026-01-12T10:00:00Z".parse().unwrap()));
        // VALARM's DESCRIPTION must not leak into the event.
        assert_eq!(evs[0].text("DESCRIPTION"), None);
        assert!(evs[1].get("RECURRENCE-ID").is_some());
    }

    #[test]
    fn update_preserves_rrule_attendees_alarms_and_overrides() {
        let changes = EventChanges {
            summary: Some("Daily sync, team".into()),
            location: Some("Room 1".into()),
            ..Default::default()
        };
        let out = apply_changes(RECURRING, &changes, madrid()).unwrap();
        assert!(out.contains("RRULE:FREQ=WEEKLY;BYDAY=MO"));
        assert!(out.contains("ATTENDEE;CN=\"Ann\""));
        assert!(out.contains("TRIGGER:-PT15M"));
        assert!(out.contains("DESCRIPTION:Reminder"), "VALARM description kept");
        assert!(out.contains("SUMMARY:Daily sync\\, team"));
        assert!(out.contains("SUMMARY:Standup (moved)"), "override untouched");
        assert!(out.contains("LOCATION:Room 1"));
        assert!(out.contains("SEQUENCE:4"));
        assert!(!out.contains("SUMMARY:Standup\r\n"));
        // Original DTSTART with TZID is kept when times don't change.
        assert!(out.contains("DTSTART;TZID=Europe/Madrid:20260112T100000"));
        assert_eq!(parse_vevents(&out).len(), 2);
    }

    #[test]
    fn moving_start_keeps_duration() {
        let changes = EventChanges {
            start: Some(EventTime::Instant("2026-01-12T14:00:00Z".parse().unwrap())),
            ..Default::default()
        };
        let out = apply_changes(RECURRING, &changes, madrid()).unwrap();
        assert!(out.contains("DTSTART:20260112T140000Z"));
        assert!(out.contains("DTEND:20260112T150000Z"));
        // The override's own DTSTART stays.
        assert!(out.contains("DTSTART;TZID=Europe/Madrid:20260119T120000"));
    }

    #[test]
    fn rejects_mixed_kinds_and_inverted_ranges() {
        let old = (
            EventTime::Instant("2026-01-12T09:00:00Z".parse().unwrap()),
            EventTime::Instant("2026-01-12T10:00:00Z".parse().unwrap()),
        );
        let d = EventTime::Date(NaiveDate::from_ymd_opt(2026, 1, 13).unwrap());
        assert!(resolve_new_span(old, None, Some(d), madrid()).is_err());
        let early = EventTime::Instant("2026-01-12T08:00:00Z".parse().unwrap());
        assert!(resolve_new_span(old, None, Some(early), madrid()).is_err());
    }

    #[test]
    fn durations() {
        assert_eq!(parse_duration("PT1H30M"), Some(Duration::minutes(90)));
        assert_eq!(parse_duration("P1W"), Some(Duration::weeks(1)));
        assert_eq!(parse_duration("-PT15M"), Some(Duration::minutes(-15)));
        assert_eq!(parse_duration("P1DT2H"), Some(Duration::hours(26)));
        assert_eq!(parse_duration("bogus"), None);
    }

    #[test]
    fn all_day_without_end_lasts_a_day() {
        let ics = "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:x\r\nDTSTART;VALUE=DATE:20260115\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
        let ev = &parse_vevents(ics)[0];
        let (s, e) = event_span(ev, madrid()).unwrap();
        assert_eq!(s, EventTime::Date(NaiveDate::from_ymd_opt(2026, 1, 15).unwrap()));
        assert_eq!(e, EventTime::Date(NaiveDate::from_ymd_opt(2026, 1, 16).unwrap()));
    }

    #[test]
    fn vendor_prefixed_tzid() {
        assert_eq!(
            resolve_tzid("/freeassociation.sourceforge.net/Tzfile/Europe/Madrid"),
            Some(madrid())
        );
    }
}
