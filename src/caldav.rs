//! The `Calendar` port, spoken over HTTP to a real CalDAV server.
//!
//! Nothing in here knows about Notion, and nothing in here reaches into the
//! server's database. It issues the same three requests a phone issues --
//! `REPORT sync-collection`, `PUT`, `DELETE` -- and reads the same answers.
//!
//! ## Entity tags keep their quotes
//!
//! An HTTP entity-tag *is* `"abc123"`, quotes included: RFC 9110 defines the
//! quoted string as the tag, not as punctuation around it. caldav-rs stores
//! it that way (`store::pg::etag_for` returns `format!("\"{..}\"")`) and
//! compares `If-Match` against it literally. The multistatus then carries it
//! XML-escaped, as `&quot;abc123&quot;`, because the writer escapes `"` along
//! with `&` and `<`.
//!
//! So a client has two chances to get this wrong, and webcaldav took both:
//! unescape the text but strip the quotes, and every conditional request is
//! built from a tag that matches nothing, so every write 412s. Here the text
//! is unescaped and otherwise left exactly as it arrived, and sent back
//! byte-for-byte.

use std::time::Duration;

use async_trait::async_trait;
use base64::Engine as _;
use quick_xml::events::Event;
use quick_xml::Reader;
use reqwest::header::{self, HeaderMap, HeaderValue};
use reqwest::{Method, StatusCode};

use crate::ports::{Calendar, Error, Result};
use crate::types::{Change, ChangeKind, SyncBatch};

const NS_DAV: &str = "DAV:";
const NS_CALDAV: &str = "urn:ietf:params:xml:ns:caldav";
const XML_CONTENT_TYPE: &str = "application/xml; charset=utf-8";
const ICS_CONTENT_TYPE: &str = "text/calendar; charset=utf-8";

/// Where the calendar is and who we are to it.
#[derive(Debug, Clone)]
pub struct CaldavConfig {
    /// Origin and any path prefix, e.g. `http://127.0.0.1:8099`. Hrefs from
    /// the server are absolute paths and get appended to this.
    pub base_url: String,
    pub username: String,
    pub password: String,
    /// The collection to sync, e.g. `/calendars/huy/work/`.
    pub collection: String,
}

impl CaldavConfig {
    /// Reads the four variables, naming the one that is missing rather than
    /// failing with a blank password and a 401 twenty minutes later.
    pub fn from_env() -> Result<Self> {
        fn var(name: &str) -> Result<String> {
            std::env::var(name)
                .map_err(|_| Error::Transport(format!("{name} is not set")))
                .and_then(|v| {
                    if v.trim().is_empty() {
                        Err(Error::Transport(format!("{name} is empty")))
                    } else {
                        Ok(v)
                    }
                })
        }
        Ok(Self {
            base_url: var("CALDAV_BASE_URL")?,
            username: var("CALDAV_USERNAME")?,
            password: var("CALDAV_PASSWORD")?,
            collection: var("CALDAV_COLLECTION")?,
        })
    }
}

pub struct CaldavClient {
    http: reqwest::Client,
    /// Without a trailing slash, so joining an href that starts with one
    /// cannot produce `//`.
    base_url: String,
    authorization: HeaderValue,
    collection: String,
}

impl CaldavClient {
    pub fn new(config: CaldavConfig) -> Result<Self> {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(60))
            .build()
            .map_err(|e| Error::Transport(e.to_string()))?;
        Self::with_http(http, config)
    }

    /// The same client over a `reqwest::Client` the caller made, which is how
    /// the tests point it at a socket of their own.
    pub fn with_http(http: reqwest::Client, config: CaldavConfig) -> Result<Self> {
        let raw = format!("{}:{}", config.username, config.password);
        let encoded = base64::engine::general_purpose::STANDARD.encode(raw);
        let mut authorization = HeaderValue::from_str(&format!("Basic {encoded}"))
            // A password with a newline in it would otherwise be a header
            // injection rather than an error.
            .map_err(|_| Error::Transport("credentials are not a valid header value".into()))?;
        authorization.set_sensitive(true);
        Ok(Self {
            http,
            base_url: config.base_url.trim_end_matches('/').to_string(),
            authorization,
            collection: config.collection,
        })
    }

    /// The collection from the configuration, for a caller that has no reason
    /// to carry one of its own.
    pub fn collection(&self) -> &str {
        &self.collection
    }

    fn url(&self, href: &str) -> String {
        if href.starts_with("http://") || href.starts_with("https://") {
            // Some servers answer with absolute URIs in `<D:href>`. RFC 4918
            // allows it, so accept it rather than gluing it onto the base.
            return href.to_string();
        }
        format!("{}/{}", self.base_url, href.trim_start_matches('/'))
    }

    fn headers(&self) -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert(header::AUTHORIZATION, self.authorization.clone());
        h
    }
}

#[async_trait]
impl Calendar for CaldavClient {
    async fn sync(&self, collection: &str, token: Option<&str>) -> Result<SyncBatch> {
        let body = sync_collection_body(token);
        let mut headers = self.headers();
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static(XML_CONTENT_TYPE),
        );
        // RFC 6578 says the report carries its own `<sync-level>`, but the
        // Depth header is still what several servers route on, and caldav-rs
        // logs it. Sending both costs nothing and matches what phones send.
        headers.insert("Depth", HeaderValue::from_static("1"));

        let response = self
            .http
            .request(report_method(), self.url(collection))
            .headers(headers)
            .body(body)
            .send()
            .await
            .map_err(|e| {
                // Counted even though it never reached the server. A read
                // that failed in the socket is still a read the bridge tried
                // to make, and leaving it out hides the outage it is evidence
                // of.
                crate::metrics::calendar_read("sync", "transport_error");
                Error::Transport(e.to_string())
            })?;

        let status = response.status();
        crate::metrics::calendar_read("sync", crate::metrics::status_class(status.as_u16()));
        let text = response
            .text()
            .await
            .map_err(|e| Error::Transport(e.to_string()))?;

        if status != StatusCode::MULTI_STATUS {
            return Err(classify(status, &text));
        }
        parse_sync_multistatus(&text)
    }

    async fn get(&self, href: &str) -> Result<Option<(String, String)>> {
        let response = self
            .http
            .get(self.url(href))
            .headers(self.headers())
            .send()
            .await
            .map_err(|e| {
                crate::metrics::calendar_read("get", "transport_error");
                Error::Transport(e.to_string())
            })?;

        let status = response.status();
        crate::metrics::calendar_read("get", crate::metrics::status_class(status.as_u16()));
        if status == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        let etag = response
            .headers()
            .get(header::ETAG)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            return Err(classify(status, &body));
        }
        let body = response
            .text()
            .await
            .map_err(|e| Error::Transport(e.to_string()))?;
        // No tag means no safe way to write it back: a PUT without If-Match
        // overwrites whatever arrived in the meantime.
        let etag = etag.ok_or_else(|| Error::Protocol(format!("no ETag on GET {href}")))?;
        Ok(Some((body, etag)))
    }

    async fn put(&self, href: &str, ics: &str, if_match: Option<&str>) -> Result<String> {
        let mut headers = self.headers();
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static(ICS_CONTENT_TYPE),
        );
        match if_match {
            // Byte-for-byte as it arrived, quotes and all. caldav-rs compares
            // this against the stored tag with `==`.
            Some(etag) => {
                let value = HeaderValue::from_str(etag)
                    .map_err(|_| Error::Protocol(format!("etag is not header-safe: {etag:?}")))?;
                headers.insert(header::IF_MATCH, value);
            }
            // "Create only if absent" is `If-None-Match: *`, not an absent
            // precondition -- without it a create silently overwrites.
            None => {
                headers.insert(header::IF_NONE_MATCH, HeaderValue::from_static("*"));
            }
        }

        let response = self
            .http
            .put(self.url(href))
            .headers(headers)
            .body(ics.to_string())
            .send()
            .await
            .map_err(|e| {
                crate::metrics::calendar_write("put", "transport_error");
                Error::Transport(e.to_string())
            })?;

        let status = response.status();
        // Every PUT, by its outcome -- including the 412s, which are the
        // server refusing a write whose If-Match no longer matched. Counting
        // only the successes would make a bridge that is losing every
        // conditional write look like a bridge that is writing nothing, and
        // those are opposite problems.
        crate::metrics::calendar_write("put", crate::metrics::status_class(status.as_u16()));
        let etag = response
            .headers()
            .get(header::ETAG)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);

        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            return Err(classify(status, &body));
        }
        etag.ok_or_else(|| {
            // Without it the bridge cannot record what it wrote, and every
            // echo of this write looks like a user edit. Better to say so.
            Error::Protocol(format!("{status} to PUT {href} carried no ETag"))
        })
    }

    async fn delete(&self, href: &str, if_match: Option<&str>) -> Result<()> {
        let mut headers = self.headers();
        if let Some(etag) = if_match {
            let value = HeaderValue::from_str(etag)
                .map_err(|_| Error::Protocol(format!("etag is not header-safe: {etag:?}")))?;
            headers.insert(header::IF_MATCH, value);
        }

        let response = self
            .http
            .delete(self.url(href))
            .headers(headers)
            .send()
            .await
            .map_err(|e| {
                crate::metrics::calendar_write("delete", "transport_error");
                Error::Transport(e.to_string())
            })?;

        let status = response.status();
        crate::metrics::calendar_write("delete", crate::metrics::status_class(status.as_u16()));
        // Already gone is the state that was asked for. It is also the normal
        // outcome of a replay: the token is stored after the batch, so a
        // crash mid-batch re-runs deletes that already happened.
        if status.is_success() || status == StatusCode::NOT_FOUND {
            return Ok(());
        }
        let body = response.text().await.unwrap_or_default();
        Err(classify(status, &body))
    }
}

fn report_method() -> Method {
    // `Method::from_bytes` cannot fail on a literal token.
    Method::from_bytes(b"REPORT").expect("REPORT is a valid method token")
}

/// The request body.
///
/// `None`, and the empty string, both mean "I have nothing" and become an
/// empty `<D:sync-token/>` -- which is what caldav-rs reads as a request for
/// the whole collection. The distinction that matters to it is between an
/// empty token and an *unreadable* one; an unreadable one is refused, which
/// is the 403 below.
pub fn sync_collection_body(token: Option<&str>) -> String {
    let token = token.unwrap_or("").trim();
    let token_element = if token.is_empty() {
        "<D:sync-token/>".to_string()
    } else {
        format!("<D:sync-token>{}</D:sync-token>", escape(token))
    };
    format!(
        r#"<?xml version="1.0" encoding="utf-8"?>
<D:sync-collection xmlns:D="{NS_DAV}" xmlns:C="{NS_CALDAV}">{token_element}<D:sync-level>1</D:sync-level><D:prop><D:getetag/><C:calendar-data/></D:prop></D:sync-collection>"#
    )
}

/// What a non-207 answer to a sync report means.
///
/// The one case that is not a generic failure: RFC 6578 has the server refuse
/// a token it does not recognise, with `valid-sync-token` in a `<D:error>`
/// body, and caldav-rs does exactly that. Folding it into `Protocol` is how a
/// bridge gets stuck forever -- it would retry the same rejected token on
/// every poll and never resync.
pub fn classify(status: StatusCode, body: &str) -> Error {
    if status == StatusCode::FORBIDDEN && body.contains("valid-sync-token") {
        return Error::SyncTokenInvalid;
    }
    // A 404 reaching here is always the collection: a missing *object* is
    // answered before this point -- `Ok(None)` on GET, success on DELETE --
    // so what is left is a REPORT, a PROPFIND or a PUT against a collection
    // that is not there. The ordinary way for that to happen is somebody
    // pressing Disconnect.
    if status == StatusCode::NOT_FOUND {
        return Error::CollectionGone;
    }
    Error::Protocol(format!("{status}: {}", truncate(body, 500)))
}

fn truncate(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let mut end = max;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &s[..end])
}

fn escape(s: &str) -> String {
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

fn local_of(raw: &[u8]) -> &str {
    let s = std::str::from_utf8(raw).unwrap_or("");
    s.rsplit(':').next().unwrap_or(s)
}

/// What one `<D:propstat>` carried, and whether it was the one that counts.
#[derive(Default)]
struct Propstat {
    status: Option<String>,
    etag: Option<String>,
    ics: Option<String>,
}

#[derive(Default)]
struct Pending {
    href: Option<String>,
    /// A `<D:status>` that is a direct child of `<D:response>`, which is the
    /// whole-resource status. The ones inside a propstat are about a property
    /// and mean something else entirely -- a client that looks for "404"
    /// anywhere in the response will call a live event deleted the moment it
    /// asks for one property the server does not have.
    status: Option<String>,
    etag: Option<String>,
    ics: Option<String>,
}

/// Parses a `207 Multi-Status` from `sync-collection` into the batch the rest
/// of the bridge works on.
///
/// Shape, from `caldav_rs::dav::xml::multistatus_with_token`: a flat list of
/// `<D:response>`, each either a bare `<D:status>` (deleted) or a
/// `<D:propstat>` carrying the properties, and then `<D:sync-token>` as a
/// sibling of all of them, last.
pub fn parse_sync_multistatus(xml: &str) -> Result<SyncBatch> {
    let mut reader = Reader::from_str(xml);
    // Deliberately *not* trimming: `<C:calendar-data>` is an iCalendar object
    // and its trailing CRLF is part of it. Whitespace between elements is
    // discarded by looking at where we are instead.
    reader.config_mut().trim_text(false);

    let mut path: Vec<String> = Vec::new();
    let mut changes = Vec::new();
    let mut token: Option<String> = None;
    let mut response: Option<Pending> = None;
    let mut propstat: Option<Propstat> = None;

    loop {
        let event = reader
            .read_event()
            .map_err(|e| Error::Protocol(format!("malformed multistatus: {e}")))?;
        match event {
            Event::Start(e) => {
                let local = local_of(e.name().as_ref()).to_string();
                match local.as_str() {
                    "response" if path.last().map(String::as_str) == Some("multistatus") => {
                        response = Some(Pending::default());
                    }
                    "propstat" if response.is_some() => propstat = Some(Propstat::default()),
                    _ => {}
                }
                path.push(local);
            }
            // `Event::Empty` is a self-closing element: it opens and closes at
            // once, so it never moves the path, and it carries no text. That
            // is exactly the shape of a 404 propstat's `<D:getetag/>`, and
            // ignoring it is how such a propstat contributes nothing.
            Event::Text(t) => {
                let text = t
                    .unescape()
                    .map_err(|e| Error::Protocol(format!("malformed text: {e}")))?
                    .into_owned();
                let Some(here) = path.last().map(String::as_str) else {
                    continue;
                };
                let parent = path.len().checked_sub(2).map(|i| path[i].as_str());
                match (parent, here) {
                    (Some("multistatus"), "sync-token") => push(&mut token, &text),
                    (Some("response"), "href") => {
                        if let Some(r) = response.as_mut() {
                            push(&mut r.href, &text);
                        }
                    }
                    (Some("response"), "status") => {
                        if let Some(r) = response.as_mut() {
                            push(&mut r.status, &text);
                        }
                    }
                    (Some("propstat"), "status") => {
                        if let Some(p) = propstat.as_mut() {
                            push(&mut p.status, &text);
                        }
                    }
                    // The quotes in `&quot;…&quot;` survive `unescape` and are
                    // kept: they are the entity-tag.
                    (Some("prop"), "getetag") => {
                        if let Some(p) = propstat.as_mut() {
                            push(&mut p.etag, &text);
                        }
                    }
                    (Some("prop"), "calendar-data") => {
                        if let Some(p) = propstat.as_mut() {
                            push(&mut p.ics, &text);
                        }
                    }
                    _ => {}
                }
            }
            Event::CData(c) => {
                // A calendar-data in CDATA is legal and some servers emit it.
                let text = String::from_utf8_lossy(c.as_ref()).into_owned();
                if path.last().map(String::as_str) == Some("calendar-data") {
                    if let Some(p) = propstat.as_mut() {
                        push(&mut p.ics, &text);
                    }
                }
            }
            Event::End(e) => {
                let local = local_of(e.name().as_ref()).to_string();
                path.pop();
                match local.as_str() {
                    "propstat" => {
                        if let (Some(p), Some(r)) = (propstat.take(), response.as_mut()) {
                            // Only the 2xx propstat has values. The 404 one
                            // lists properties the server does not have, and
                            // taking an etag from it would be taking nothing.
                            if is_ok(p.status.as_deref()) {
                                if p.etag.is_some() {
                                    r.etag = p.etag;
                                }
                                if p.ics.is_some() {
                                    r.ics = p.ics;
                                }
                            }
                        }
                    }
                    "response" => {
                        if let Some(r) = response.take() {
                            changes.push(finish(r)?);
                        }
                    }
                    _ => {}
                }
            }
            Event::Eof => break,
            _ => {}
        }
    }

    let next_token = token.ok_or_else(|| {
        // Without it there is nothing to store, and the next poll would
        // resync the whole collection -- forever. Say so rather than
        // returning a batch that quietly loses the client's place.
        Error::Protocol("sync-collection answered without a <D:sync-token>".into())
    })?;
    Ok(SyncBatch {
        changes,
        next_token,
    })
}

fn push(slot: &mut Option<String>, text: &str) {
    match slot {
        Some(existing) => existing.push_str(text),
        None => *slot = Some(text.to_string()),
    }
}

/// `HTTP/1.1 200 OK` -> 200. An unparseable status line is treated as not-ok,
/// which is the safe direction: it drops a property rather than inventing one.
fn status_code(line: Option<&str>) -> Option<u16> {
    line?.split_whitespace().nth(1)?.parse().ok()
}

fn is_ok(line: Option<&str>) -> bool {
    matches!(status_code(line), Some(c) if (200..300).contains(&c))
}

fn finish(r: Pending) -> Result<Change> {
    let href = r
        .href
        .ok_or_else(|| Error::Protocol("a <D:response> carried no <D:href>".into()))?;
    let code = status_code(r.status.as_deref());
    // 404 is what caldav-rs emits for a deleted object; 410 is what other
    // servers emit for the same thing. Both mean "drop your copy".
    if matches!(code, Some(404) | Some(410)) {
        return Ok(Change {
            href,
            kind: ChangeKind::Gone,
        });
    }
    match (r.etag, r.ics) {
        (Some(etag), Some(ics)) => Ok(Change {
            href,
            kind: ChangeKind::Present { ics, etag },
        }),
        // A response that is neither gone nor complete is the server and this
        // client disagreeing. Failing here keeps the token unstored, so the
        // batch is retried rather than half-applied and marked done.
        (etag, ics) => Err(Error::Protocol(format!(
            "<D:response> for {href} has no resource status and is missing {}",
            match (etag.is_some(), ics.is_some()) {
                (false, false) => "both getetag and calendar-data",
                (false, true) => "getetag",
                _ => "calendar-data",
            }
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The event as caldav-rs stores and serves it: CRLF throughout, which is
    /// what iCalendar requires. `escape_into` leaves CR alone -- it escapes
    /// only `& < > " '` -- so these bytes go into the XML raw, and the `&` in
    /// the summary is the one character here that comes back escaped.
    const STANDUP: &str = "BEGIN:VCALENDAR\r\n\
         VERSION:2.0\r\n\
         PRODID:-//caldav-rs//EN\r\n\
         BEGIN:VEVENT\r\n\
         UID:standup\r\n\
         DTSTART:20260112T090000Z\r\n\
         DTEND:20260112T091500Z\r\n\
         SUMMARY:Standup & coffee\r\n\
         END:VEVENT\r\n\
         END:VCALENDAR\r\n";

    /// Built by hand to the shapes in `caldav_rs::dav::xml`: one root element
    /// with every prefix declared on it, no whitespace between elements, the
    /// ETag escaped as `&quot;…&quot;` by `escape_into`, a deleted object as a
    /// bare `<D:status>` from `Response::gone`, and the `<D:sync-token>` added
    /// last by `multistatus_with_token`. Within the 200 propstat the order is
    /// `fill_object_full`'s: the meta properties, then calendar-data.
    fn multistatus() -> String {
        format!(
            concat!(
                r#"<?xml version="1.0" encoding="utf-8"?>"#,
                r#"<D:multistatus xmlns:D="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav" "#,
                r#"xmlns:CS="http://calendarserver.org/ns/" xmlns:I="http://apple.com/ns/ical/">"#,
                r#"<D:response><D:href>/calendars/alice/work/standup.ics</D:href>"#,
                r#"<D:propstat><D:prop>"#,
                r#"<D:getetag>&quot;6f1d2c3b4a59687706f1d2c3b4a59687&quot;</D:getetag>"#,
                r#"<C:calendar-data>{}</C:calendar-data>"#,
                r#"</D:prop><D:status>HTTP/1.1 200 OK</D:status></D:propstat>"#,
                r#"</D:response>"#,
                r#"<D:response><D:href>/calendars/alice/work/cancelled.ics</D:href>"#,
                r#"<D:status>HTTP/1.1 404 Not Found</D:status>"#,
                r#"</D:response>"#,
                r#"<D:sync-token>http://caldav-rs/ns/sync/42</D:sync-token>"#,
                r#"</D:multistatus>"#,
            ),
            STANDUP.replace('&', "&amp;")
        )
    }

    #[test]
    fn a_multistatus_yields_a_present_a_gone_and_the_token() {
        let batch = parse_sync_multistatus(&multistatus()).expect("parses");

        assert_eq!(batch.next_token, "http://caldav-rs/ns/sync/42");
        assert_eq!(batch.changes.len(), 2, "{:?}", batch.changes);

        assert_eq!(batch.changes[0].href, "/calendars/alice/work/standup.ics");
        let ChangeKind::Present { ics, etag } = &batch.changes[0].kind else {
            panic!("first response is present: {:?}", batch.changes[0].kind);
        };
        assert_eq!(etag, "\"6f1d2c3b4a59687706f1d2c3b4a59687\"");
        assert!(ics.contains("UID:standup"), "{ics}");
        // `&amp;` in the body is XML escaping, not part of the event.
        assert!(ics.contains("SUMMARY:Standup & coffee"), "{ics}");

        assert_eq!(batch.changes[1].href, "/calendars/alice/work/cancelled.ics");
        assert_eq!(batch.changes[1].kind, ChangeKind::Gone);
    }

    #[test]
    fn an_etag_keeps_its_quotes_from_the_wire_to_the_next_request() {
        // The bug that made webcaldav fail against this server: the quotes
        // are the entity-tag, so a tag that arrives as `&quot;abc&quot;` has
        // to come out as `"abc"` and go back out the same way.
        let batch = parse_sync_multistatus(&multistatus()).expect("parses");
        let ChangeKind::Present { etag, .. } = &batch.changes[0].kind else {
            panic!("expected a present change");
        };
        assert!(etag.starts_with('"') && etag.ends_with('"'), "{etag:?}");
        assert_eq!(etag.trim_matches('"'), "6f1d2c3b4a59687706f1d2c3b4a59687");
        // And it is header-safe exactly as it stands, which is what `put`
        // relies on when it sets `If-Match`.
        let header = HeaderValue::from_str(etag).expect("etag is header-safe");
        assert_eq!(
            header.to_str().unwrap(),
            "\"6f1d2c3b4a59687706f1d2c3b4a59687\""
        );
    }

    #[test]
    fn the_ics_keeps_its_crlf_line_endings() {
        // caldav-rs stores and serves CRLF, as iCalendar requires. An ICS
        // that arrives with bare LF would hash differently, so every echo of
        // the bridge's own write would look like a user edit.
        let batch = parse_sync_multistatus(&multistatus()).expect("parses");
        let ChangeKind::Present { ics, .. } = &batch.changes[0].kind else {
            panic!("expected a present change");
        };
        assert_eq!(ics, STANDUP, "the body must survive the XML byte for byte");
    }

    #[test]
    fn a_404_propstat_does_not_make_a_live_event_look_deleted() {
        // Asking for a property the server does not have gets a second
        // propstat with 404 in it, alongside the 200 one. Reading "404"
        // anywhere in the response as "deleted" is a real client bug.
        let xml = concat!(
            r#"<D:multistatus xmlns:D="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav">"#,
            r#"<D:response><D:href>/calendars/alice/work/a.ics</D:href>"#,
            r#"<D:propstat><D:prop><D:getetag>&quot;aa&quot;</D:getetag>"#,
            r#"<C:calendar-data>BEGIN:VCALENDAR
END:VCALENDAR
</C:calendar-data>"#,
            r#"</D:prop><D:status>HTTP/1.1 200 OK</D:status></D:propstat>"#,
            r#"<D:propstat><D:prop><I:calendar-color/></D:prop>"#,
            r#"<D:status>HTTP/1.1 404 Not Found</D:status></D:propstat>"#,
            r#"</D:response>"#,
            r#"<D:sync-token>http://caldav-rs/ns/sync/7</D:sync-token></D:multistatus>"#,
        );
        let batch = parse_sync_multistatus(xml).expect("parses");
        assert_eq!(batch.changes.len(), 1);
        assert!(
            matches!(&batch.changes[0].kind, ChangeKind::Present { etag, .. } if etag == "\"aa\""),
            "{:?}",
            batch.changes[0].kind
        );
    }

    #[test]
    fn an_empty_collection_is_a_token_and_nothing_else() {
        let xml = concat!(
            r#"<D:multistatus xmlns:D="DAV:">"#,
            r#"<D:sync-token>http://caldav-rs/ns/sync/0</D:sync-token>"#,
            r#"</D:multistatus>"#,
        );
        let batch = parse_sync_multistatus(xml).expect("parses");
        assert!(batch.changes.is_empty());
        assert_eq!(batch.next_token, "http://caldav-rs/ns/sync/0");
    }

    #[test]
    fn a_multistatus_without_a_token_is_refused() {
        let xml = r#"<D:multistatus xmlns:D="DAV:"></D:multistatus>"#;
        assert!(matches!(
            parse_sync_multistatus(xml),
            Err(Error::Protocol(_))
        ));
    }

    #[test]
    fn a_403_naming_valid_sync_token_is_not_a_generic_error() {
        // Verbatim from `caldav_rs::dav::handlers::precondition`.
        let body = concat!(
            r#"<?xml version="1.0" encoding="utf-8"?>"#,
            r#"<D:error xmlns:D="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav">"#,
            r#"<C:valid-sync-token/></D:error>"#,
        );
        assert!(matches!(
            classify(StatusCode::FORBIDDEN, body),
            Error::SyncTokenInvalid
        ));
    }

    #[test]
    fn a_404_is_the_collection_being_gone() {
        // Unlinking removes the calendar while a sync task is still running
        // against it. As a Protocol error this logged at ERROR, so pressing
        // Disconnect produced a burst of errors describing the thing that
        // had just been asked for.
        assert!(matches!(
            classify(StatusCode::NOT_FOUND, ""),
            Error::CollectionGone
        ));
    }

    #[test]
    fn other_404_adjacent_statuses_stay_generic() {
        for s in [
            StatusCode::GONE,
            StatusCode::BAD_REQUEST,
            StatusCode::INTERNAL_SERVER_ERROR,
            StatusCode::CONFLICT,
        ] {
            assert!(matches!(classify(s, ""), Error::Protocol(_)), "{s}");
        }
    }

    #[test]
    fn other_403s_stay_generic() {
        let body = concat!(
            r#"<D:error xmlns:D="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav">"#,
            r#"<C:no-uid-conflict/></D:error>"#,
        );
        // A 403 for a different precondition must not trigger a full resync.
        assert!(matches!(
            classify(StatusCode::FORBIDDEN, body),
            Error::Protocol(_)
        ));
        assert!(matches!(
            classify(StatusCode::UNAUTHORIZED, "valid-sync-token"),
            Error::Protocol(_)
        ));
    }

    #[test]
    fn the_request_asks_for_what_the_bridge_needs() {
        let body = sync_collection_body(None);
        assert!(body.contains("<D:sync-token/>"), "{body}");
        assert!(body.contains("<D:sync-level>1</D:sync-level>"), "{body}");
        assert!(body.contains("<D:getetag/>"), "{body}");
        assert!(body.contains("<C:calendar-data/>"), "{body}");

        let with = sync_collection_body(Some("http://caldav-rs/ns/sync/42"));
        assert!(
            with.contains("<D:sync-token>http://caldav-rs/ns/sync/42</D:sync-token>"),
            "{with}"
        );
        // An empty stored token means the same as no token at all, which is
        // how the loop clears it: `Store` has no `clear`.
        assert_eq!(sync_collection_body(Some("")), sync_collection_body(None));
        assert!(sync_collection_body(Some("a&b")).contains("<D:sync-token>a&amp;b</D:sync-token>"));
    }

    #[test]
    fn hrefs_join_onto_the_base_without_doubling_the_slash() {
        let client = CaldavClient::with_http(
            reqwest::Client::new(),
            CaldavConfig {
                base_url: "http://127.0.0.1:8099/".into(),
                username: "alice".into(),
                password: "hunter2".into(),
                collection: "/calendars/alice/work/".into(),
            },
        )
        .expect("builds");
        assert_eq!(
            client.url("/calendars/alice/work/a.ics"),
            "http://127.0.0.1:8099/calendars/alice/work/a.ics"
        );
        assert_eq!(
            client.url("http://elsewhere/x.ics"),
            "http://elsewhere/x.ics"
        );
        assert_eq!(client.collection(), "/calendars/alice/work/");
    }

    #[test]
    fn basic_auth_is_what_rfc_7617_says_it_is() {
        let client = CaldavClient::with_http(
            reqwest::Client::new(),
            CaldavConfig {
                base_url: "http://x".into(),
                username: "alice".into(),
                password: "hunter2".into(),
                collection: "/c/".into(),
            },
        )
        .expect("builds");
        // base64("alice:hunter2")
        assert_eq!(
            client.authorization.to_str().unwrap(),
            "Basic YWxpY2U6aHVudGVyMg=="
        );
        assert!(client.authorization.is_sensitive());
    }

    // --- over a socket, so the mapping is tested through reqwest too ---

    /// One request, one canned response, and the request handed back. Enough
    /// HTTP to prove the client's wiring without a CalDAV server anywhere.
    async fn one_shot(response: &'static str) -> (String, tokio::task::JoinHandle<String>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut seen = Vec::new();
            let mut buf = [0u8; 4096];
            loop {
                let n = socket.read(&mut buf).await.unwrap();
                seen.extend_from_slice(&buf[..n]);
                let text = String::from_utf8_lossy(&seen).into_owned();
                let Some(head_end) = text.find("\r\n\r\n") else {
                    continue;
                };
                let len = text[..head_end]
                    .lines()
                    .find_map(|l| {
                        let (k, v) = l.split_once(':')?;
                        k.eq_ignore_ascii_case("content-length")
                            .then(|| v.trim().parse::<usize>().ok())?
                    })
                    .unwrap_or(0);
                if seen.len() >= head_end + 4 + len || n == 0 {
                    break;
                }
            }
            socket.write_all(response.as_bytes()).await.unwrap();
            socket.flush().await.unwrap();
            socket.shutdown().await.ok();
            String::from_utf8_lossy(&seen).into_owned()
        });
        (format!("http://{addr}"), handle)
    }

    fn client_for(base_url: String) -> CaldavClient {
        CaldavClient::with_http(
            reqwest::Client::new(),
            CaldavConfig {
                base_url,
                username: "alice".into(),
                password: "hunter2".into(),
                collection: "/calendars/alice/work/".into(),
            },
        )
        .expect("builds")
    }

    /// The distinction the new variant rests on, through reqwest rather
    /// than asserted about the source: a missing *object* is answered before
    /// `classify` ever sees the status, so a 404 reaching it is the
    /// collection. If that stops being true, one deleted event reads as the
    /// whole calendar having vanished and the bridge stops reporting a real
    /// failure.
    #[tokio::test]
    async fn a_missing_object_is_not_the_collection_being_gone() {
        let response = "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\
                        Connection: close\r\n\r\n";
        let (base, server) = one_shot(response).await;
        let got = client_for(base).get("/calendars/alice/work/ev1.ics").await;
        assert!(
            matches!(got, Ok(None)),
            "a missing event was read as the collection being gone: {got:?}"
        );
        server.await.unwrap();
    }

    #[tokio::test]
    async fn a_404_on_the_collection_is_collection_gone() {
        let response = "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\
                        Connection: close\r\n\r\n";
        let (base, server) = one_shot(response).await;
        let got = client_for(base).sync("/calendars/alice/work/", None).await;
        assert!(
            matches!(got, Err(Error::CollectionGone)),
            "expected CollectionGone, got {got:?}"
        );
        server.await.unwrap();
    }

    #[tokio::test]
    async fn sync_sends_a_report_and_reads_the_batch_back() {
        let body = multistatus();
        let body: &str = Box::leak(body.into_boxed_str());
        let response: &'static str = Box::leak(
            format!(
                "HTTP/1.1 207 Multi-Status\r\nContent-Type: application/xml\r\n\
                 Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .into_boxed_str(),
        );
        let (base, server) = one_shot(response).await;
        let client = client_for(base);

        let batch = client
            .sync(
                "/calendars/alice/work/",
                Some("http://caldav-rs/ns/sync/40"),
            )
            .await
            .expect("syncs");
        assert_eq!(batch.changes.len(), 2);
        assert_eq!(batch.next_token, "http://caldav-rs/ns/sync/42");

        let request = server.await.unwrap();
        assert!(
            request.starts_with("REPORT /calendars/alice/work/ HTTP/1.1"),
            "{request}"
        );
        assert!(
            request.contains("authorization: Basic YWxpY2U6aHVudGVyMg=="),
            "{request}"
        );
        assert!(request.contains("depth: 1"), "{request}");
        assert!(
            request.contains("<D:sync-token>http://caldav-rs/ns/sync/40</D:sync-token>"),
            "{request}"
        );
        assert!(
            request.contains("<D:sync-level>1</D:sync-level>"),
            "{request}"
        );
        assert!(request.contains("<C:calendar-data/>"), "{request}");
    }

    #[tokio::test]
    async fn a_rejected_token_comes_back_as_sync_token_invalid() {
        let body = concat!(
            r#"<?xml version="1.0" encoding="utf-8"?>"#,
            r#"<D:error xmlns:D="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav">"#,
            r#"<C:valid-sync-token/></D:error>"#,
        );
        let response: &'static str = Box::leak(
            format!(
                "HTTP/1.1 403 Forbidden\r\nContent-Type: application/xml\r\n\
                 Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .into_boxed_str(),
        );
        let (base, server) = one_shot(response).await;
        let client = client_for(base);

        let err = client
            .sync("/calendars/alice/work/", Some("urn:from-another-server"))
            .await
            .expect_err("a rejected token is an error");
        assert!(matches!(err, Error::SyncTokenInvalid), "{err:?}");
        server.await.unwrap();
    }

    #[tokio::test]
    async fn put_sends_the_etag_back_with_its_quotes_on() {
        let response = "HTTP/1.1 204 No Content\r\nETag: \"ff00ff00\"\r\n\
                        Content-Length: 0\r\nConnection: close\r\n\r\n";
        let (base, server) = one_shot(response).await;
        let client = client_for(base);

        let etag = client
            .put(
                "/calendars/alice/work/a.ics",
                "BEGIN:VCALENDAR\r\nEND:VCALENDAR\r\n",
                Some("\"6f1d2c3b\""),
            )
            .await
            .expect("puts");
        assert_eq!(etag, "\"ff00ff00\"");

        let request = server.await.unwrap();
        assert!(
            request.starts_with("PUT /calendars/alice/work/a.ics"),
            "{request}"
        );
        // Quotes included, exactly as received. Stripping them is the bug.
        assert!(request.contains("if-match: \"6f1d2c3b\""), "{request}");
        assert!(request.contains("content-type: text/calendar"), "{request}");
    }

    #[tokio::test]
    async fn put_without_an_etag_refuses_to_overwrite() {
        let response = "HTTP/1.1 201 Created\r\nETag: \"abc\"\r\n\
                        Content-Length: 0\r\nConnection: close\r\n\r\n";
        let (base, server) = one_shot(response).await;
        let client = client_for(base);

        client
            .put("/calendars/alice/work/new.ics", "BEGIN:VCALENDAR\r\n", None)
            .await
            .expect("creates");
        let request = server.await.unwrap();
        assert!(request.contains("if-none-match: *"), "{request}");
        assert!(!request.contains("if-match:"), "{request}");
    }

    #[tokio::test]
    async fn delete_is_conditional_and_tolerates_already_gone() {
        let response = "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
        let (base, server) = one_shot(response).await;
        let client = client_for(base);

        // A replayed batch deletes something that is already deleted. That is
        // the desired state, not a failure.
        client
            .delete("/calendars/alice/work/a.ics", Some("\"abc\""))
            .await
            .expect("already gone is fine");
        let request = server.await.unwrap();
        assert!(
            request.starts_with("DELETE /calendars/alice/work/a.ics"),
            "{request}"
        );
        assert!(request.contains("if-match: \"abc\""), "{request}");
    }

    #[tokio::test]
    async fn a_failed_delete_is_reported() {
        let response = "HTTP/1.1 412 Precondition Failed\r\nContent-Length: 0\r\n\
                        Connection: close\r\n\r\n";
        let (base, server) = one_shot(response).await;
        let client = client_for(base);

        let err = client
            .delete("/calendars/alice/work/a.ics", Some("\"stale\""))
            .await
            .expect_err("a stale tag must not look like success");
        assert!(matches!(err, Error::Protocol(_)), "{err:?}");
        server.await.unwrap();
    }
}
