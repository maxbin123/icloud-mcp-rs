//! Minimal WebDAV client for iCloud's CalDAV and CardDAV servers.
//!
//! Every request, including redirects and any URL handed back by the model,
//! goes through [`DavClient::check_url`]: credentials are only ever sent over
//! HTTPS to `*.icloud.com`.

use std::time::Duration;

use reqwest::header::{HeaderMap, HeaderValue, CONTENT_TYPE, ETAG, LOCATION};
use reqwest::{Method, StatusCode};
use url::Url;

use crate::config::Credentials;
use crate::error::{Error, Result};

pub const NS_DAV: &str = "DAV:";
pub const NS_CALDAV: &str = "urn:ietf:params:xml:ns:caldav";
pub const NS_CARDDAV: &str = "urn:ietf:params:xml:ns:carddav";
pub const NS_CS: &str = "http://calendarserver.org/ns/";
pub const NS_APPLE_ICAL: &str = "http://apple.com/ns/ical/";

const MAX_REDIRECTS: usize = 5;

/// One `<D:response>` of a multistatus body.
#[derive(Debug, Clone)]
pub struct DavResponse {
    pub href: Url,
    /// Properties from `propstat` blocks with a 2xx status.
    pub props: Vec<Prop>,
}

impl DavResponse {
    pub fn prop(&self, ns: &str, name: &str) -> Option<&Prop> {
        self.props.iter().find(|p| p.ns == ns && p.name == name)
    }

    pub fn text(&self, ns: &str, name: &str) -> Option<String> {
        self.prop(ns, name)
            .map(|p| p.text.trim().to_string())
            .filter(|t| !t.is_empty())
    }
}

#[derive(Debug, Clone)]
pub struct Prop {
    pub ns: String,
    pub name: String,
    /// Concatenated text of the element and all descendants.
    pub text: String,
    /// Text of every descendant `DAV:href`.
    pub hrefs: Vec<String>,
    /// Every descendant element as (namespace, local name, `name` attribute).
    pub descendants: Vec<(String, String, Option<String>)>,
}

impl Prop {
    pub fn has_descendant(&self, ns: &str, name: &str) -> bool {
        self.descendants.iter().any(|(n, l, _)| n == ns && l == name)
    }
}

pub enum Precondition<'a> {
    None,
    /// Only create; fail if something already exists at the URL.
    IfNoneMatchAny,
    /// Only overwrite this exact version.
    IfMatch(&'a str),
}

pub struct DavClient {
    http: reqwest::Client,
    credentials: Option<Credentials>,
}

impl DavClient {
    pub fn new(credentials: Option<Credentials>) -> Self {
        let http = reqwest::Client::builder()
            .user_agent(concat!("icloud-mcp/", env!("CARGO_PKG_VERSION")))
            .timeout(Duration::from_secs(60))
            .connect_timeout(Duration::from_secs(15))
            // Redirects are followed by hand so the method, body and
            // credentials survive them, and every hop is checked.
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("failed to build HTTP client");
        Self { http, credentials }
    }

    /// Credentials may only travel over HTTPS to an iCloud host.
    pub fn check_url(url: &Url) -> Result<()> {
        let host = url.host_str().unwrap_or_default().to_ascii_lowercase();
        let icloud = host == "icloud.com" || host.ends_with(".icloud.com");
        if url.scheme() != "https" || !icloud {
            return Err(Error::invalid(format!(
                "Refusing to send iCloud credentials to {url}: only https://*.icloud.com URLs \
                 are accepted"
            )));
        }
        Ok(())
    }

    async fn send(
        &self,
        method: Method,
        url: &Url,
        headers: HeaderMap,
        body: Option<String>,
    ) -> Result<reqwest::Response> {
        let creds = self.credentials.as_ref().ok_or(Error::NotConfigured)?;
        let mut url = url.clone();
        for _ in 0..=MAX_REDIRECTS {
            Self::check_url(&url)?;
            let mut req = self
                .http
                .request(method.clone(), url.clone())
                .basic_auth(&creds.username, Some(creds.password.expose()))
                .headers(headers.clone());
            if let Some(b) = &body {
                req = req.body(b.clone());
            }
            let resp = req.send().await?;
            let status = resp.status();
            if matches!(status.as_u16(), 301 | 302 | 303 | 307 | 308) {
                if let Some(loc) = resp.headers().get(LOCATION).and_then(|v| v.to_str().ok()) {
                    url = url
                        .join(loc)
                        .map_err(|e| Error::Dav(format!("bad redirect {loc:?}: {e}")))?;
                    tracing::debug!("following redirect to {url}");
                    continue;
                }
            }
            return Ok(resp);
        }
        Err(Error::Dav(format!("too many redirects for {url}")))
    }

    /// Map an HTTP failure status to an error, reading the body for context.
    async fn ensure_success(resp: reqwest::Response, what: &str) -> Result<reqwest::Response> {
        let status = resp.status();
        if status.is_success() {
            return Ok(resp);
        }
        let url = resp.url().to_string();
        let body = resp.text().await.unwrap_or_default();
        let snippet: String = body.chars().take(300).collect();
        Err(match status {
            StatusCode::UNAUTHORIZED => Error::Unauthorized(format!("{what}: HTTP 401")),
            StatusCode::NOT_FOUND | StatusCode::GONE => Error::NotFound(url),
            StatusCode::PRECONDITION_FAILED => Error::Conflict(url),
            StatusCode::FORBIDDEN => {
                Error::Dav(format!("{what}: permission denied (HTTP 403) for {url}"))
            }
            _ => Error::Dav(format!("{what}: HTTP {status} for {url} {snippet}")),
        })
    }

    async fn multistatus(
        &self,
        method: &str,
        url: &Url,
        depth: &str,
        body: String,
    ) -> Result<Vec<DavResponse>> {
        let mut headers = HeaderMap::new();
        headers.insert(
            CONTENT_TYPE,
            HeaderValue::from_static("application/xml; charset=utf-8"),
        );
        headers.insert("Depth", HeaderValue::from_str(depth).expect("valid depth"));
        let method = Method::from_bytes(method.as_bytes()).expect("valid method");
        let resp = self.send(method.clone(), url, headers, Some(body)).await?;
        let resp = Self::ensure_success(resp, method.as_str()).await?;
        let base = resp.url().clone();
        let text = resp.text().await?;
        parse_multistatus(&text, &base)
    }

    pub async fn propfind(&self, url: &Url, depth: &str, props: &str) -> Result<Vec<DavResponse>> {
        let body = format!(
            r#"<?xml version="1.0" encoding="utf-8"?>
<D:propfind xmlns:D="DAV:" xmlns:C="{NS_CALDAV}" xmlns:CR="{NS_CARDDAV}" xmlns:CS="{NS_CS}" xmlns:A="{NS_APPLE_ICAL}"><D:prop>{props}</D:prop></D:propfind>"#
        );
        self.multistatus("PROPFIND", url, depth, body).await
    }

    pub async fn report(&self, url: &Url, depth: &str, body: String) -> Result<Vec<DavResponse>> {
        self.multistatus("REPORT", url, depth, body).await
    }

    /// GET a resource, returning its body and ETag.
    pub async fn get(&self, url: &Url) -> Result<(String, Option<String>)> {
        let resp = self.send(Method::GET, url, HeaderMap::new(), None).await?;
        let resp = Self::ensure_success(resp, "GET").await?;
        let etag = header_string(resp.headers(), ETAG);
        Ok((resp.text().await?, etag))
    }

    pub async fn put(
        &self,
        url: &Url,
        body: String,
        content_type: &'static str,
        pre: Precondition<'_>,
    ) -> Result<Option<String>> {
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_TYPE, HeaderValue::from_static(content_type));
        match pre {
            Precondition::None => {}
            Precondition::IfNoneMatchAny => {
                headers.insert("If-None-Match", HeaderValue::from_static("*"));
            }
            Precondition::IfMatch(etag) => {
                let v = HeaderValue::from_str(etag)
                    .map_err(|_| Error::Dav(format!("unusable ETag {etag:?}")))?;
                headers.insert("If-Match", v);
            }
        }
        let resp = self.send(Method::PUT, url, headers, Some(body)).await?;
        let resp = Self::ensure_success(resp, "PUT").await?;
        Ok(header_string(resp.headers(), ETAG))
    }

    pub async fn delete(&self, url: &Url) -> Result<()> {
        let resp = self.send(Method::DELETE, url, HeaderMap::new(), None).await?;
        Self::ensure_success(resp, "DELETE").await?;
        Ok(())
    }

    /// RFC 6764 bootstrap: root → current-user-principal → `home_prop` href.
    pub async fn discover_home(
        &self,
        root: &str,
        well_known: &str,
        home_ns: &str,
        home_name: &str,
    ) -> Result<Url> {
        let root = Url::parse(root).expect("valid root URL");
        let principal_prop = "<D:current-user-principal/>";

        let mut principal = None;
        for candidate in [root.clone(), root.join(well_known).expect("valid path")] {
            match self.propfind(&candidate, "0", principal_prop).await {
                Ok(responses) => {
                    principal = responses
                        .iter()
                        .find_map(|r| r.prop(NS_DAV, "current-user-principal"))
                        .and_then(|p| p.hrefs.first().cloned())
                        .and_then(|h| candidate.join(&h).ok());
                    if principal.is_some() {
                        break;
                    }
                }
                Err(e @ (Error::Unauthorized(_) | Error::Network(_) | Error::NotConfigured)) => {
                    return Err(e);
                }
                Err(e) => tracing::debug!("principal lookup at {candidate} failed: {e}"),
            }
        }
        let principal = principal
            .ok_or_else(|| Error::Dav(format!("no current-user-principal found at {root}")))?;

        let prefix = if home_ns == NS_CALDAV { "C" } else { "CR" };
        let responses = self
            .propfind(&principal, "0", &format!("<{prefix}:{home_name}/>"))
            .await?;
        responses
            .iter()
            .find_map(|r| r.prop(home_ns, home_name))
            .and_then(|p| p.hrefs.first().cloned())
            .and_then(|h| principal.join(&h).ok())
            .ok_or_else(|| Error::Dav(format!("no {home_name} found for {principal}")))
    }
}

fn header_string(headers: &HeaderMap, name: reqwest::header::HeaderName) -> Option<String> {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string)
}

pub fn xml_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(c),
        }
    }
    out
}

fn status_code(text: &str) -> Option<u16> {
    // "HTTP/1.1 404 Not Found"
    text.split_whitespace().nth(1)?.parse().ok()
}

pub fn parse_multistatus(xml: &str, base: &Url) -> Result<Vec<DavResponse>> {
    let doc = roxmltree::Document::parse(xml)
        .map_err(|e| Error::Dav(format!("invalid XML from server: {e}")))?;
    let is = |n: &roxmltree::Node, ns: &str, name: &str| {
        n.is_element() && n.tag_name().name() == name && n.tag_name().namespace() == Some(ns)
    };
    let text_of = |n: roxmltree::Node| -> String {
        n.descendants()
            .filter(|d| d.is_text())
            .filter_map(|d| d.text())
            .collect()
    };

    let mut out = Vec::new();
    for resp in doc.descendants().filter(|n| is(n, NS_DAV, "response")) {
        let Some(href) = resp.children().find(|c| is(c, NS_DAV, "href")) else {
            continue;
        };
        let href_text = text_of(href);
        let Ok(href) = base.join(href_text.trim()) else {
            continue;
        };
        let mut props = Vec::new();
        for propstat in resp.children().filter(|c| is(c, NS_DAV, "propstat")) {
            let ok = propstat
                .children()
                .find(|c| is(c, NS_DAV, "status"))
                .and_then(|s| status_code(&text_of(s)))
                .is_none_or(|code| (200..300).contains(&code));
            if !ok {
                continue;
            }
            for prop in propstat.children().filter(|c| is(c, NS_DAV, "prop")) {
                for p in prop.children().filter(|c| c.is_element()) {
                    props.push(Prop {
                        ns: p.tag_name().namespace().unwrap_or_default().to_string(),
                        name: p.tag_name().name().to_string(),
                        text: text_of(p),
                        hrefs: p
                            .descendants()
                            .filter(|d| is(d, NS_DAV, "href"))
                            .map(|d| text_of(d).trim().to_string())
                            .collect(),
                        descendants: p
                            .descendants()
                            .skip(1)
                            .filter(|d| d.is_element())
                            .map(|d| {
                                (
                                    d.tag_name().namespace().unwrap_or_default().to_string(),
                                    d.tag_name().name().to_string(),
                                    d.attribute("name").map(str::to_string),
                                )
                            })
                            .collect(),
                    });
                }
            }
        }
        out.push(DavResponse { href, props });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_icloud_https_urls_are_allowed() {
        let ok = |s: &str| DavClient::check_url(&Url::parse(s).unwrap()).is_ok();
        assert!(ok("https://caldav.icloud.com/"));
        assert!(ok("https://p42-caldav.icloud.com:443/123/calendars/home/x.ics"));
        assert!(!ok("http://caldav.icloud.com/"));
        assert!(!ok("https://evil.example.com/"));
        assert!(!ok("https://icloud.com.evil.example/"));
        assert!(!ok("https://evilicloud.com/"));
    }

    #[test]
    fn parses_calendar_home_listing() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<multistatus xmlns="DAV:">
  <response>
    <href>/123/calendars/home/</href>
    <propstat>
      <prop>
        <displayname>Home</displayname>
        <resourcetype><collection/><calendar xmlns="urn:ietf:params:xml:ns:caldav"/></resourcetype>
        <supported-calendar-component-set xmlns="urn:ietf:params:xml:ns:caldav">
          <comp name="VEVENT"/>
        </supported-calendar-component-set>
        <calendar-color xmlns="http://apple.com/ns/ical/">#FF2968FF</calendar-color>
      </prop>
      <status>HTTP/1.1 200 OK</status>
    </propstat>
    <propstat>
      <prop><getctag xmlns="http://calendarserver.org/ns/"/></prop>
      <status>HTTP/1.1 404 Not Found</status>
    </propstat>
  </response>
</multistatus>"#;
        let base = Url::parse("https://p42-caldav.icloud.com:443/123/calendars/").unwrap();
        let rs = parse_multistatus(xml, &base).unwrap();
        assert_eq!(rs.len(), 1);
        let r = &rs[0];
        assert_eq!(r.href.as_str(), "https://p42-caldav.icloud.com/123/calendars/home/");
        assert_eq!(r.text(NS_DAV, "displayname").as_deref(), Some("Home"));
        assert!(r.prop(NS_DAV, "resourcetype").unwrap().has_descendant(NS_CALDAV, "calendar"));
        let comps = &r.prop(NS_CALDAV, "supported-calendar-component-set").unwrap().descendants;
        assert_eq!(comps[0].2.as_deref(), Some("VEVENT"));
        assert!(r.prop(NS_CS, "getctag").is_none(), "404 propstat must be ignored");
    }
}
