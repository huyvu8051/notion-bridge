//! Google Calendar as a `Calendar`, over the REST API.
//!
//! Not over CalDAV, and that was measured rather than assumed. Google's
//! CalDAV v2 endpoint answers `403` to a token carrying `calendar.events` --
//! while answering `401` to no token and to a bad one, so it parses the
//! credential and then refuses the permission. Both free-tier scopes were
//! tried. See `experiments/google-caldav-result.md`.
//!
//! ## Why synthesising iCalendar is sound here, and would not be elsewhere
//!
//! `ports.rs` promises that a write edits the text the calendar already
//! holds, because for a CalDAV server that stored text *is* the event:
//! rebuilding it from the handful of fields Notion keeps would drop the
//! recurrence rule, the alarms, and every X- property the writing client put
//! there.
//!
//! Google stores JSON. There is no richer text behind the API for a
//! round-trip to destroy -- what this module cannot express in iCalendar is
//! what Google itself does not model. The invariant protects an artifact that
//! does not exist on this side.
//!
//! That makes synthesis correct here and a data-loss bug against a real
//! CalDAV server. The distinction is the reason this module exists separately
//! from `caldav.rs` rather than sharing its body.
//!
//! ## Identity
//!
//! An href is the Google event id, which is unique within a calendar and
//! stable across edits -- the two things `event_link` needs of it. The UID
//! carried in the synthesised iCalendar is Google's `iCalUID`, which is what
//! other calendar systems will have seen.

use crate::mapping;
use crate::ports::{Calendar, Error, Provider, Result};
use crate::types::{Change, ChangeKind, EventFields, SyncBatch};
use async_trait::async_trait;
use chrono::{DateTime, NaiveDate, SecondsFormat, Utc};
use serde_json::{json, Value};
use std::time::{Duration, Instant};
use tokio::sync::Mutex;

const API: &str = "https://www.googleapis.com/calendar/v3";
const TOKEN_URL: &str = "https://oauth2.googleapis.com/token";

/// Minted tokens are good for an hour. Refreshing a minute early costs one
/// request and removes the race where a token passes the check here and
/// expires in flight.
const EXPIRY_MARGIN: Duration = Duration::from_secs(60);

#[derive(Clone, Debug)]
pub struct GoogleConfig {
    /// The calendar to sync, e.g. `someone@gmail.com` or a secondary
    /// calendar's id. Not the display name: those are not unique.
    pub calendar_id: String,
    /// The long-lived half of the grant, from `google_connection`.
    ///
    /// No access token is carried or stored. They last an hour, so a
    /// persisted one would be wrong more often than right, and it would be a
    /// second place to invalidate when a grant is revoked.
    pub refresh_token: String,
    /// The app's own credentials, the same for every link. From the
    /// environment rather than the portal: they identify the bridge, not the
    /// person.
    pub client_id: String,
    pub client_secret: String,
    /// The `google_connection` row, so a refusal is recorded against the
    /// right grant. `None` for a config built outside the portal.
    pub connection_id: Option<i64>,
}

pub struct GoogleClient {
    http: reqwest::Client,
    cfg: GoogleConfig,
    /// The current access token and the moment it stops being usable.
    ///
    /// A mutex rather than a lock-free cell because the refresh must happen
    /// once: both sync directions run concurrently against one client, and
    /// two simultaneous refreshes would spend two of the grant's requests to
    /// arrive at the same answer.
    token: Mutex<Option<(String, Instant)>>,
}

fn transport(e: impl std::fmt::Display) -> Error {
    Error::Transport(e.to_string())
}

impl GoogleClient {
    pub fn new(cfg: GoogleConfig) -> Result<Self> {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(60))
            .build()
            .map_err(transport)?;
        Ok(Self {
            http,
            cfg,
            token: Mutex::new(None),
        })
    }

    /// A usable access token, minting one if the held token is missing or
    /// near its end.
    ///
    /// `invalid_grant` is the one answer that no amount of retrying fixes:
    /// the user revoked access, changed their password, or let an unverified
    /// app's refresh token lapse. It becomes `Unauthorized`, which stops the
    /// link and records the refusal where the owner will see it. Every other
    /// failure here is transient and stays transient.
    async fn access_token(&self) -> Result<String> {
        let mut held = self.token.lock().await;
        if let Some((t, until)) = held.as_ref() {
            if Instant::now() < *until {
                return Ok(t.clone());
            }
        }

        let resp = self
            .http
            .post(TOKEN_URL)
            .form(&[
                ("grant_type", "refresh_token"),
                ("refresh_token", self.cfg.refresh_token.as_str()),
                ("client_id", self.cfg.client_id.as_str()),
                ("client_secret", self.cfg.client_secret.as_str()),
            ])
            .send()
            .await
            .map_err(transport)?;

        let status = resp.status();
        let body: Value = resp.json().await.map_err(transport)?;

        if !status.is_success() {
            return Err(refresh_failure(status.as_u16(), &body));
        }

        let token = body["access_token"]
            .as_str()
            .ok_or_else(|| Error::Protocol("token response carried no access_token".into()))?
            .to_string();
        let lifetime = Duration::from_secs(body["expires_in"].as_u64().unwrap_or(3600));
        let until = Instant::now() + lifetime.saturating_sub(EXPIRY_MARGIN);
        *held = Some((token.clone(), until));
        Ok(token)
    }

    fn events_url(&self) -> String {
        format!(
            "{API}/calendars/{}/events",
            urlencode(&self.cfg.calendar_id)
        )
    }

    fn event_url(&self, id: &str) -> String {
        format!("{}/{}", self.events_url(), urlencode(id))
    }

    async fn req(&self, m: reqwest::Method, url: &str) -> Result<reqwest::RequestBuilder> {
        Ok(self
            .http
            .request(m, url)
            .bearer_auth(self.access_token().await?))
    }
}

/// Percent-encodes the characters that actually appear in calendar and event
/// ids and would otherwise change the path: `@`, `/`, `#`, `?`, space.
///
/// A whole URL-encoding crate for five characters would be a dependency to
/// audit for no gain; a calendar id is an email address or an opaque
/// base32-ish string, not arbitrary text.
fn urlencode(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

#[async_trait]
impl Calendar for GoogleClient {
    /// `events.list` with a `syncToken` is the same bargain as
    /// `sync-collection`: hand back what you were given, receive only what
    /// changed, and a new token to store after applying it.
    ///
    /// `collection` is ignored -- the calendar is fixed by the config, the
    /// same way `CaldavClient` is bound to one collection. It stays in the
    /// signature because the trait serves both.
    ///
    /// Google expires sync tokens and answers `410` when it does. That maps
    /// onto `SyncTokenInvalid`, which `sync::sync_once` already knows how to
    /// recover from -- it retries once from nothing. Doing the full re-list
    /// inside this function instead would hide a *second* refusal, which is
    /// not a stale token but a broken collection or the wrong credentials.
    async fn sync(&self, _collection: &str, token: Option<&str>) -> Result<SyncBatch> {
        let mut changes = Vec::new();
        let mut page: Option<String> = None;
        let next_token;

        loop {
            let mut q: Vec<(&str, String)> = vec![
                ("maxResults", "250".into()),
                ("showDeleted", "true".into()),
                ("singleEvents", "false".into()),
            ];
            match (&page, token) {
                // A page token carries the original query's terms; sending
                // syncToken alongside it is an error on Google's side.
                (Some(p), _) => q.push(("pageToken", p.clone())),
                (None, Some(t)) => q.push(("syncToken", t.to_string())),
                (None, None) => {}
            }

            let resp = self
                .req(reqwest::Method::GET, &self.events_url())
                .await?
                .query(&q)
                .send()
                .await
                .map_err(transport)?;

            if resp.status() == reqwest::StatusCode::GONE {
                return Err(Error::SyncTokenInvalid);
            }
            if resp.status() == reqwest::StatusCode::NOT_FOUND {
                return Err(Error::CollectionGone);
            }
            if !resp.status().is_success() {
                return Err(Error::Protocol(format!("events.list: {}", resp.status())));
            }

            let body: Value = resp.json().await.map_err(transport)?;
            for item in body["items"].as_array().into_iter().flatten() {
                changes.push(change_from_event(item)?);
            }

            match body["nextPageToken"].as_str() {
                Some(p) => page = Some(p.to_string()),
                None => {
                    next_token = body["nextSyncToken"]
                        .as_str()
                        .ok_or_else(|| {
                            Error::Protocol("events.list finished without a nextSyncToken".into())
                        })?
                        .to_string();
                    break;
                }
            }
        }

        Ok(SyncBatch {
            changes,
            next_token,
        })
    }

    async fn get(&self, href: &str) -> Result<Option<(String, String)>> {
        let resp = self
            .req(reqwest::Method::GET, &self.event_url(href))
            .await?
            .send()
            .await
            .map_err(transport)?;
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !resp.status().is_success() {
            return Err(Error::Protocol(format!("events.get: {}", resp.status())));
        }
        let ev: Value = resp.json().await.map_err(transport)?;
        // A cancelled event still answers 200. To everything above this, gone
        // is gone.
        if ev["status"].as_str() == Some("cancelled") {
            return Ok(None);
        }
        let etag = etag_of(&ev)?;
        Ok(Some((ics_from_event(&ev)?, etag)))
    }

    /// Writes the fields the bridge owns, leaving every other property of the
    /// Google event alone.
    ///
    /// `PATCH`, not `PUT`: Google's update replaces the resource, so a full
    /// write would clear attendees, reminders, conferencing and colour --
    /// things this bridge never set and has no business removing. That is the
    /// same instinct as `apply_fields_to_ics` editing the original text, kept
    /// through a different mechanism because the artifact is different.
    ///
    /// `if_match: None` means "create only if absent", which on this API is a
    /// plain insert: an id that already exists is refused with 409.
    async fn put(&self, href: &str, ics: &str, if_match: Option<&str>) -> Result<String> {
        let fields = mapping::fields_from_ics(ics)
            .ok_or_else(|| Error::Protocol("could not read the event being written".into()))?;
        let body = event_from_fields(&fields, href);

        let resp = match if_match {
            None => {
                self.req(reqwest::Method::POST, &self.events_url())
                    .await?
                    .json(&body)
                    .send()
                    .await
            }
            Some(tag) => {
                self.req(reqwest::Method::PATCH, &self.event_url(href))
                    .await?
                    .header(reqwest::header::IF_MATCH, tag)
                    .json(&body)
                    .send()
                    .await
            }
        }
        .map_err(transport)?;

        if resp.status() == reqwest::StatusCode::PRECONDITION_FAILED {
            return Err(Error::Protocol(
                "the event changed in Google since it was read".into(),
            ));
        }
        if !resp.status().is_success() {
            return Err(Error::Protocol(format!("events write: {}", resp.status())));
        }
        let ev: Value = resp.json().await.map_err(transport)?;
        etag_of(&ev)
    }

    async fn delete(&self, href: &str, if_match: Option<&str>) -> Result<()> {
        let mut r = self
            .req(reqwest::Method::DELETE, &self.event_url(href))
            .await?;
        if let Some(tag) = if_match {
            r = r.header(reqwest::header::IF_MATCH, tag);
        }
        let resp = r.send().await.map_err(transport)?;
        // 404 and 410 both mean the thing this was asked to remove is already
        // absent, which is the state the caller wanted.
        if resp.status().is_success()
            || resp.status() == reqwest::StatusCode::NOT_FOUND
            || resp.status() == reqwest::StatusCode::GONE
        {
            return Ok(());
        }
        Err(Error::Protocol(format!("events.delete: {}", resp.status())))
    }
}

/// Classifies a failed token refresh.
///
/// Google answers `400` both for a grant that is dead and for a request that
/// was malformed, so the status alone cannot tell them apart. The `error`
/// field is what separates "stop, and tell the owner" from "try again in
/// thirty seconds" -- and getting that wrong in either direction is costly:
/// retrying a revoked grant forever leaves somebody's calendar silently
/// stopped, while treating a transient blip as revocation unlinks a working
/// connection.
fn refresh_failure(status: u16, body: &Value) -> Error {
    let kind = body["error"].as_str().unwrap_or_default();
    if kind == "invalid_grant" {
        return Error::Unauthorized(
            Provider::Google,
            body["error_description"]
                .as_str()
                .unwrap_or("refresh token rejected")
                .to_string(),
        );
    }
    Error::Transport(format!("token refresh: {status} {kind}"))
}

fn etag_of(ev: &Value) -> Result<String> {
    ev["etag"]
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| Error::Protocol("event carried no etag".into()))
}

fn change_from_event(ev: &Value) -> Result<Change> {
    let href = ev["id"]
        .as_str()
        .ok_or_else(|| Error::Protocol("event carried no id".into()))?
        .to_string();
    // Deletions arrive as a tombstone rather than by vanishing, which is the
    // half CalDAV makes hard. `showDeleted=true` is what keeps them coming.
    if ev["status"].as_str() == Some("cancelled") {
        return Ok(Change {
            href,
            kind: ChangeKind::Gone,
        });
    }
    Ok(Change {
        href,
        kind: ChangeKind::Present {
            ics: ics_from_event(ev)?,
            etag: etag_of(ev)?,
        },
    })
}

/// Google's event resource -> iCalendar text.
///
/// Only the properties the bridge carries. See the module header for why that
/// is not the quiet data loss the same shortcut would be against CalDAV.
fn ics_from_event(ev: &Value) -> Result<String> {
    let uid = ev["iCalUID"]
        .as_str()
        .or_else(|| ev["id"].as_str())
        .ok_or_else(|| Error::Protocol("event carried neither iCalUID nor id".into()))?;

    let (dtstart, all_day) = ical_time(&ev["start"])?;
    let dtend = ical_time(&ev["end"]).ok().map(|(s, _)| s);

    let mut out = String::from(
        "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//notion-bridge//google//EN\r\nBEGIN:VEVENT\r\n",
    );
    out.push_str(&format!("UID:{}\r\n", escape(uid)));
    let prefix = if all_day { ";VALUE=DATE" } else { "" };
    out.push_str(&format!("DTSTART{prefix}:{dtstart}\r\n"));
    if let Some(e) = dtend {
        out.push_str(&format!("DTEND{prefix}:{e}\r\n"));
    }
    for (prop, key) in [
        ("SUMMARY", "summary"),
        ("DESCRIPTION", "description"),
        ("LOCATION", "location"),
    ] {
        if let Some(v) = ev[key].as_str().filter(|v| !v.is_empty()) {
            out.push_str(&format!("{prop}:{}\r\n", escape(v)));
        }
    }
    out.push_str("END:VEVENT\r\nEND:VCALENDAR\r\n");
    Ok(out)
}

/// `{ "dateTime": "...", "timeZone": "..." }` or `{ "date": "YYYY-MM-DD" }`.
///
/// A timed event is emitted as UTC. The offset is already in the RFC 3339
/// string Google returns, so `timeZone` is a display hint rather than
/// something that has to be resolved -- which is the one piece of
/// `mapping.rs`'s warning about TZID that does not apply here.
fn ical_time(v: &Value) -> Result<(String, bool)> {
    if let Some(d) = v["date"].as_str() {
        let d: NaiveDate = d
            .parse()
            .map_err(|_| Error::Protocol(format!("unreadable all-day date {d:?}")))?;
        return Ok((d.format("%Y%m%d").to_string(), true));
    }
    let dt = v["dateTime"]
        .as_str()
        .ok_or_else(|| Error::Protocol("event time had neither date nor dateTime".into()))?;
    let parsed: DateTime<Utc> = DateTime::parse_from_rfc3339(dt)
        .map_err(|_| Error::Protocol(format!("unreadable dateTime {dt:?}")))?
        .with_timezone(&Utc);
    Ok((
        parsed
            .to_rfc3339_opts(SecondsFormat::Secs, true)
            .replace(['-', ':'], "")
            .replace("+0000", "Z"),
        false,
    ))
}

/// The fields Notion owns -> a Google patch body.
///
/// `id` is sent only on create. Google rejects an attempt to change it, and
/// sending it unchanged on a patch is noise.
fn event_from_fields(f: &EventFields, href: &str) -> Value {
    let mut body = json!({
        "summary": f.summary,
        "description": f.description,
        "location": f.location,
        "start": google_time(f.start, f.all_day),
        "end": google_time(f.end.unwrap_or(f.start), f.all_day),
    });
    if !href.is_empty() {
        body["id"] = json!(href);
        body["iCalUID"] = json!(f.uid);
    }
    body
}

fn google_time(t: DateTime<Utc>, all_day: bool) -> Value {
    if all_day {
        json!({ "date": t.format("%Y-%m-%d").to_string() })
    } else {
        json!({ "dateTime": t.to_rfc3339_opts(SecondsFormat::Secs, true) })
    }
}

/// RFC 5545 §3.3.11: backslash, semicolon, comma and newline are the four
/// characters that end a property value early if left alone.
fn escape(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('\n', "\\n")
        .replace(';', "\\;")
        .replace(',', "\\,")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn timed() -> Value {
        json!({
            "id": "abc123",
            "etag": "\"3412345678\"",
            "iCalUID": "abc123@google.com",
            "status": "confirmed",
            "summary": "Standup",
            "description": "daily",
            "location": "Room 2",
            "start": { "dateTime": "2026-12-14T09:00:00+07:00", "timeZone": "Asia/Ho_Chi_Minh" },
            "end":   { "dateTime": "2026-12-14T09:15:00+07:00", "timeZone": "Asia/Ho_Chi_Minh" }
        })
    }

    #[test]
    fn a_timed_event_becomes_ics_in_utc() {
        let ics = ics_from_event(&timed()).unwrap();
        // +07:00 09:00 is 02:00Z. Getting this wrong is the silent failure
        // mapping.rs warns about, just from the other direction.
        assert!(ics.contains("DTSTART:20261214T020000Z"), "{ics}");
        assert!(ics.contains("DTEND:20261214T021500Z"), "{ics}");
        assert!(ics.contains("UID:abc123@google.com"));
        assert!(ics.contains("SUMMARY:Standup"));
    }

    #[test]
    fn an_all_day_event_keeps_its_date_and_says_so() {
        let mut ev = timed();
        ev["start"] = json!({ "date": "2026-12-14" });
        ev["end"] = json!({ "date": "2026-12-15" });
        let ics = ics_from_event(&ev).unwrap();
        assert!(ics.contains("DTSTART;VALUE=DATE:20261214"), "{ics}");
        assert!(ics.contains("DTEND;VALUE=DATE:20261215"), "{ics}");
    }

    #[test]
    fn the_synthesised_ics_reads_back_as_the_fields_it_came_from() {
        // The round trip that matters: everything above this module reaches
        // the event through mapping::fields_from_ics, so text this module
        // emits has to survive that parser.
        let ics = ics_from_event(&timed()).unwrap();
        let f = mapping::fields_from_ics(&ics).expect("synthesised ics must parse");
        assert_eq!(f.summary, "Standup");
        assert_eq!(f.location, "Room 2");
        assert_eq!(f.start.to_rfc3339(), "2026-12-14T02:00:00+00:00");
        assert!(!f.all_day);
    }

    #[test]
    fn a_cancelled_event_is_a_deletion_not_a_body() {
        let mut ev = timed();
        ev["status"] = json!("cancelled");
        // A tombstone carries no fields, so anything that tried to read one
        // would fail rather than report an empty event.
        match change_from_event(&ev).unwrap().kind {
            ChangeKind::Gone => {}
            other => panic!("expected Gone, got {other:?}"),
        }
    }

    #[test]
    fn separators_in_a_summary_do_not_end_the_property() {
        let mut ev = timed();
        ev["summary"] = json!("Review: a, b; c\\d");
        let ics = ics_from_event(&ev).unwrap();
        assert!(ics.contains(r"SUMMARY:Review: a\, b\; c\\d"), "{ics}");
    }

    #[test]
    fn a_missing_etag_is_an_error_rather_than_an_empty_tag() {
        // An empty tag would be sent back as If-Match and match nothing,
        // turning every write into a lost update.
        let mut ev = timed();
        ev["etag"] = json!(null);
        assert!(etag_of(&ev).is_err());
    }

    #[test]
    fn a_patch_body_does_not_carry_the_id_when_there_is_no_href() {
        let f = EventFields {
            uid: "u@x".into(),
            summary: "s".into(),
            description: String::new(),
            location: String::new(),
            start: "2026-12-14T02:00:00Z".parse().unwrap(),
            end: None,
            all_day: false,
        };
        let body = event_from_fields(&f, "");
        assert!(body.get("id").is_none());
        // end defaults to start rather than being omitted: Google rejects an
        // event with no end.
        assert_eq!(body["end"]["dateTime"], json!("2026-12-14T02:00:00Z"));
    }

    #[test]
    fn a_revoked_grant_stops_the_link_rather_than_being_retried() {
        let body = json!({
            "error": "invalid_grant",
            "error_description": "Token has been expired or revoked."
        });
        match refresh_failure(400, &body) {
            Error::Unauthorized(Provider::Google, d) => assert!(d.contains("revoked")),
            other => panic!("expected an unauthorized for google, got {other:?}"),
        }
    }

    #[test]
    fn a_transient_refresh_failure_is_not_mistaken_for_revocation() {
        // Same 400 Google uses for a dead grant. Treating this as revocation
        // would unlink a working connection on a passing blip.
        let body = json!({ "error": "slow_down" });
        assert!(matches!(refresh_failure(400, &body), Error::Transport(_)));
        // And a 500 carries no error field at all.
        assert!(matches!(
            refresh_failure(500, &json!({})),
            Error::Transport(_)
        ));
    }

    #[test]
    fn calendar_ids_with_an_at_sign_survive_the_path() {
        assert_eq!(urlencode("a@b.com"), "a%40b.com");
        assert_eq!(urlencode("plain-id_1.2~3"), "plain-id_1.2~3");
    }
}
