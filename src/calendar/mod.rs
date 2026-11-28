//! iCloud Calendar over CalDAV (RFC 4791).

pub mod ical;

use std::sync::Arc;
use std::time::{Duration as StdDuration, Instant};

use chrono::{DateTime, Duration, Utc};
use schemars::JsonSchema;
use serde::Serialize;
use tokio::sync::Mutex;
use url::Url;

use crate::config::{CALDAV_URL, Config};
use crate::dav::{DavClient, NS_APPLE_ICAL, NS_CALDAV, NS_DAV, Precondition};
use crate::error::{Error, Result};
use crate::util::{TimeInput, iso};
use ical::{EventChanges, EventTime, NewEvent};

const CALENDAR_CACHE_TTL: StdDuration = StdDuration::from_secs(300);

#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct Calendar {
    pub name: String,
    /// Handle to pass as `calendarUrl`.
    pub url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Component types the calendar holds, e.g. VEVENT or VTODO.
    pub components: Vec<String>,
    pub writable: bool,
}

impl Calendar {
    fn holds_events(&self) -> bool {
        self.components.is_empty() || self.components.iter().any(|c| c == "VEVENT")
    }
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct Attendee {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub email: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct Event {
    pub summary: String,
    /// RFC 3339 date-time, or YYYY-MM-DD for all-day events.
    pub start: String,
    /// RFC 3339 date-time, or YYYY-MM-DD (exclusive) for all-day events.
    pub end: String,
    pub all_day: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub location: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub calendar: String,
    /// Handle to pass as `eventUrl` to update-event / delete-event.
    pub url: String,
    pub uid: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub organizer: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub attendees: Vec<Attendee>,
    /// True when this is one occurrence of a repeating series.
    pub recurring: bool,
    #[serde(skip)]
    sort_key: DateTime<Utc>,
}

pub struct CalDav {
    cfg: Arc<Config>,
    dav: DavClient,
    home: Mutex<Option<Url>>,
    calendars: Mutex<Option<(Instant, Vec<Calendar>)>>,
}

pub struct CreatedEvent {
    pub url: String,
    pub uid: String,
    pub calendar: String,
    pub start: String,
    pub end: String,
}

impl CalDav {
    pub fn new(cfg: Arc<Config>) -> Self {
        Self {
            dav: DavClient::new(cfg.credentials.clone()),
            cfg,
            home: Mutex::new(None),
            calendars: Mutex::new(None),
        }
    }

    async fn home(&self) -> Result<Url> {
        let mut home = self.home.lock().await;
        if let Some(h) = home.as_ref() {
            return Ok(h.clone());
        }
        let url = self
            .dav
            .discover_home(CALDAV_URL, "/.well-known/caldav", NS_CALDAV, "calendar-home-set")
            .await?;
        *home = Some(url.clone());
        Ok(url)
    }

    /// Verify credentials by running discovery; returns the calendar home.
    pub async fn check(&self) -> Result<String> {
        Ok(self.home().await?.to_string())
    }

    pub async fn list_calendars(&self) -> Result<Vec<Calendar>> {
        let mut cache = self.calendars.lock().await;
        if let Some((at, cals)) = cache.as_ref() {
            if at.elapsed() < CALENDAR_CACHE_TTL {
                return Ok(cals.clone());
            }
        }
        let home = self.home().await?;
        let responses = self
            .dav
            .propfind(
                &home,
                "1",
                "<D:resourcetype/><D:displayname/><D:current-user-privilege-set/>\
                 <C:supported-calendar-component-set/><C:calendar-description/>\
                 <A:calendar-color/>",
            )
            .await?;

        let mut cals: Vec<Calendar> = responses
            .iter()
            .filter(|r| {
                r.prop(NS_DAV, "resourcetype")
                    .is_some_and(|p| p.has_descendant(NS_CALDAV, "calendar"))
            })
            .map(|r| {
                let components = r
                    .prop(NS_CALDAV, "supported-calendar-component-set")
                    .map(|p| {
                        p.descendants
                            .iter()
                            .filter(|(ns, n, _)| ns == NS_CALDAV && n == "comp")
                            .filter_map(|(_, _, a)| a.clone())
                            .collect()
                    })
                    .unwrap_or_default();
                let writable = r
                    .prop(NS_DAV, "current-user-privilege-set")
                    .map(|p| {
                        ["all", "write", "write-content", "bind"]
                            .iter()
                            .any(|w| p.has_descendant(NS_DAV, w))
                    })
                    .unwrap_or(true);
                Calendar {
                    name: r
                        .text(NS_DAV, "displayname")
                        .unwrap_or_else(|| "Untitled calendar".into()),
                    url: r.href.to_string(),
                    color: r.text(NS_APPLE_ICAL, "calendar-color"),
                    description: r.text(NS_CALDAV, "calendar-description"),
                    components,
                    writable,
                }
            })
            .collect();
        cals.sort_by_key(|c| c.name.to_lowercase());
        *cache = Some((Instant::now(), cals.clone()));
        Ok(cals)
    }

    async fn event_calendars(&self) -> Result<Vec<Calendar>> {
        Ok(self
            .list_calendars()
            .await?
            .into_iter()
            .filter(Calendar::holds_events)
            .collect())
    }

    async fn find_calendar(&self, url: &str) -> Result<Calendar> {
        let cals = self.event_calendars().await?;
        let wanted = normalize_collection(url);
        cals.iter()
            .find(|c| normalize_collection(&c.url) == wanted || c.name.eq_ignore_ascii_case(url))
            .cloned()
            .ok_or_else(|| {
                let names: Vec<String> =
                    cals.iter().map(|c| format!("{} ({})", c.name, c.url)).collect();
                Error::invalid(format!(
                    "Unknown calendar {url:?}. Available calendars: {}",
                    names.join(", ")
                ))
            })
    }

    pub async fn list_events(
        &self,
        count: usize,
        days_ahead: i64,
        calendar: Option<&str>,
    ) -> Result<Vec<Event>> {
        let cals = match calendar {
            Some(c) => vec![self.find_calendar(c).await?],
            None => self.event_calendars().await?,
        };
        let start = Utc::now();
        let end = start + Duration::days(days_ahead);

        let results =
            futures::future::join_all(cals.iter().map(|c| self.query_events(c, start, end))).await;

        let mut events = Vec::new();
        let mut first_err = None;
        let mut any_ok = false;
        for (cal, res) in cals.iter().zip(results) {
            match res {
                Ok(evs) => {
                    any_ok = true;
                    events.extend(evs);
                }
                Err(e) => {
                    tracing::warn!("calendar {:?}: {e}", cal.name);
                    first_err.get_or_insert(e);
                }
            }
        }
        if let (false, Some(e)) = (any_ok, first_err) {
            return Err(e);
        }
        events.sort_by_key(|e| e.sort_key);
        events.truncate(count);
        Ok(events)
    }

    async fn query_events(
        &self,
        cal: &Calendar,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
    ) -> Result<Vec<Event>> {
        let url = Url::parse(&cal.url).map_err(|e| Error::Dav(e.to_string()))?;
        let (s, e) = (ical::fmt_utc(start), ical::fmt_utc(end));
        let query = |expand: bool| {
            let data = if expand {
                format!(r#"<C:calendar-data><C:expand start="{s}" end="{e}"/></C:calendar-data>"#)
            } else {
                "<C:calendar-data/>".to_string()
            };
            format!(
                r#"<?xml version="1.0" encoding="utf-8"?>
<C:calendar-query xmlns:D="DAV:" xmlns:C="{NS_CALDAV}">
<D:prop><D:getetag/>{data}</D:prop>
<C:filter><C:comp-filter name="VCALENDAR"><C:comp-filter name="VEVENT">
<C:time-range start="{s}" end="{e}"/>
</C:comp-filter></C:comp-filter></C:filter>
</C:calendar-query>"#
            )
        };

        // Ask the server to expand recurring events into their occurrences;
        // fall back to unexpanded data if it refuses.
        let responses = match self.dav.report(&url, "1", query(true)).await {
            Ok(r) => r,
            Err(Error::Dav(msg)) => {
                tracing::debug!("expanded query refused ({msg}); retrying without expand");
                self.dav.report(&url, "1", query(false)).await?
            }
            Err(e) => return Err(e),
        };

        let tz = self.cfg.timezone;
        let mut out = Vec::new();
        for r in responses {
            let Some(data) = r.prop(NS_CALDAV, "calendar-data").map(|p| p.text.clone()) else {
                continue;
            };
            let vevents = ical::parse_vevents(&data);
            let has_series = vevents.iter().any(|v| v.get("RRULE").is_some());
            for v in &vevents {
                let Some((es, ee)) = ical::event_span(v, tz) else { continue };
                let (si, ei) = (es.instant(tz), ee.instant(tz));
                let rrule = v.get("RRULE").is_some();
                let overlaps = ei > start && si < end || (si == ei && si >= start && si < end);
                // An unexpanded series matched the time range, so it occurs in
                // the window even though DTSTART is in the past.
                if !overlaps && !rrule {
                    continue;
                }
                out.push(Event {
                    summary: v.text("SUMMARY").unwrap_or_else(|| "(No title)".into()),
                    start: fmt_event_time(es, tz),
                    end: fmt_event_time(ee, tz),
                    all_day: matches!(es, EventTime::Date(_)),
                    location: v.text("LOCATION"),
                    description: v.text("DESCRIPTION"),
                    calendar: cal.name.clone(),
                    url: r.href.to_string(),
                    uid: v.text("UID").unwrap_or_default(),
                    status: v.text("STATUS"),
                    organizer: v.get("ORGANIZER").map(|o| {
                        let email = strip_mailto(&o.value);
                        match o.param("CN") {
                            Some(cn) => format!("{cn} <{email}>"),
                            None => email,
                        }
                    }),
                    attendees: v
                        .all("ATTENDEE")
                        .map(|a| Attendee {
                            name: a.param("CN").map(str::to_string),
                            email: strip_mailto(&a.value),
                            status: a.param("PARTSTAT").map(str::to_string),
                        })
                        .collect(),
                    recurring: has_series || v.get("RECURRENCE-ID").is_some(),
                    sort_key: if overlaps { si } else { start },
                });
            }
        }
        Ok(out)
    }

    pub async fn create_event(
        &self,
        summary: &str,
        start: TimeInput,
        end: Option<TimeInput>,
        description: Option<&str>,
        location: Option<&str>,
        calendar: Option<&str>,
    ) -> Result<CreatedEvent> {
        let tz = self.cfg.timezone;
        let (start, end) = create_span(start, end, tz)?;

        let cal = match calendar {
            Some(c) => self.find_calendar(c).await?,
            None => self
                .event_calendars()
                .await?
                .into_iter()
                .find(|c| c.writable && c.components.iter().any(|x| x == "VEVENT"))
                .ok_or_else(|| Error::NotFound("no writable event calendar".into()))?,
        };
        if !cal.writable {
            return Err(Error::invalid(format!("Calendar {:?} is read-only", cal.name)));
        }

        let uid = uuid::Uuid::new_v4().to_string().to_uppercase();
        let body = ical::build_event(&NewEvent {
            uid: &uid,
            summary,
            start,
            end,
            description,
            location,
        });
        let cal_url = Url::parse(&normalize_collection(&cal.url))
            .map_err(|e| Error::Dav(e.to_string()))?;
        let url = cal_url
            .join(&format!("{uid}.ics"))
            .map_err(|e| Error::Dav(e.to_string()))?;
        self.dav
            .put(&url, body, "text/calendar; charset=utf-8", Precondition::IfNoneMatchAny)
            .await?;
        Ok(CreatedEvent {
            url: url.to_string(),
            uid,
            calendar: cal.name,
            start: fmt_event_time(start, tz),
            end: fmt_event_time(end, tz),
        })
    }

    pub async fn update_event(&self, handle: &str, changes: EventChanges) -> Result<String> {
        let url = self.resolve_item(handle).await?;
        let (ics, etag) = self.dav.get(&url).await?;
        let updated = ical::apply_changes(&ics, &changes, self.cfg.timezone)?;
        let pre = etag
            .as_deref()
            .map(Precondition::IfMatch)
            .unwrap_or(Precondition::None);
        self.dav
            .put(&url, updated, "text/calendar; charset=utf-8", pre)
            .await?;
        Ok(url.to_string())
    }

    pub async fn delete_event(&self, handle: &str) -> Result<String> {
        let url = self.resolve_item(handle).await?;
        self.dav.delete(&url).await?;
        Ok(url.to_string())
    }

    /// Turn a handle from list-events into a URL, refusing anything that
    /// looks like a collection so a mix-up can't delete a whole calendar.
    async fn resolve_item(&self, handle: &str) -> Result<Url> {
        let handle = handle.trim();
        let url = if handle.starts_with("https://") || handle.starts_with("http://") {
            Url::parse(handle).map_err(|e| Error::invalid(format!("Invalid event URL: {e}")))?
        } else {
            self.home()
                .await?
                .join(handle)
                .map_err(|e| Error::invalid(format!("Invalid event URL: {e}")))?
        };
        DavClient::check_url(&url)?;
        if url.path().ends_with('/') {
            return Err(Error::invalid(
                "That URL is a calendar, not an event. Pass the event's url from list-events.",
            ));
        }
        Ok(url)
    }
}

fn create_span(
    start: TimeInput,
    end: Option<TimeInput>,
    tz: chrono_tz::Tz,
) -> Result<(EventTime, EventTime)> {
    let (start, end): (EventTime, EventTime) = match (start, end) {
        // All-day: the caller's end date is inclusive; DTEND is exclusive.
        (TimeInput::Date(s), Some(TimeInput::Date(e))) => {
            (EventTime::Date(s), EventTime::Date(e + Duration::days(1)))
        }
        (TimeInput::Date(s), None) => (EventTime::Date(s), EventTime::Date(s + Duration::days(1))),
        (TimeInput::Instant(s), Some(TimeInput::Instant(e))) => {
            (EventTime::Instant(s), EventTime::Instant(e))
        }
        (TimeInput::Instant(s), None) => {
            (EventTime::Instant(s), EventTime::Instant(s + Duration::hours(1)))
        }
        _ => {
            return Err(Error::invalid(
                "start and end must both be dates (YYYY-MM-DD, all-day) or both date-times",
            ));
        }
    };
    if end.instant(tz) <= start.instant(tz) {
        return Err(Error::invalid("end must be after start"));
    }
    Ok((start, end))
}

/// Convert an update's `end` input with the same inclusive-date rule as create.
pub fn end_input(t: TimeInput) -> EventTime {
    match t {
        TimeInput::Date(d) => EventTime::Date(d + Duration::days(1)),
        TimeInput::Instant(i) => EventTime::Instant(i),
    }
}

fn fmt_event_time(t: EventTime, tz: chrono_tz::Tz) -> String {
    match t {
        EventTime::Date(d) => d.format("%Y-%m-%d").to_string(),
        EventTime::Instant(i) => iso(i, tz),
    }
}

fn strip_mailto(v: &str) -> String {
    let v = v.trim();
    match v.get(..7) {
        Some(p) if p.eq_ignore_ascii_case("mailto:") => v[7..].to_string(),
        _ => v.to_string(),
    }
}

fn normalize_collection(url: &str) -> String {
    let u = url.trim();
    let u = Url::parse(u).map(|u| u.to_string()).unwrap_or_else(|_| u.to_string());
    if u.ends_with('/') { u } else { format!("{u}/") }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::NaiveDate;

    #[test]
    fn all_day_end_is_inclusive() {
        let tz: chrono_tz::Tz = "UTC".parse().unwrap();
        let d = |day| TimeInput::Date(NaiveDate::from_ymd_opt(2026, 1, day).unwrap());
        let (s, e) = create_span(d(15), Some(d(17)), tz).unwrap();
        assert_eq!(s, EventTime::Date(NaiveDate::from_ymd_opt(2026, 1, 15).unwrap()));
        assert_eq!(e, EventTime::Date(NaiveDate::from_ymd_opt(2026, 1, 18).unwrap()));
        assert!(create_span(d(15), Some(d(14)), tz).is_err());
    }

    #[test]
    fn mailto_is_stripped() {
        assert_eq!(strip_mailto("MAILTO:a@b.com"), "a@b.com");
        assert_eq!(strip_mailto("a@b.com"), "a@b.com");
    }
}
