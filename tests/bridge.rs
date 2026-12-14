//! The join between the pieces, with both ends faked.
//!
//! These are the rules no single component can be wrong about on its own:
//! the echo, and the trace left before an API call that cannot be asked twice.

use std::sync::Mutex;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use notion_bridge::bridge::Bridge;
use notion_bridge::ports::{Error, Notion, Result, Store};
use notion_bridge::types::*;

const CAL: &str = "/calendars/alice/work/";

fn ics(uid: &str, summary: &str) -> String {
    format!(
        "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\nUID:{uid}\r\n\
DTSTAMP:20260101T000000Z\r\nDTSTART:20260105T090000Z\r\nDTEND:20260105T100000Z\r\n\
SUMMARY:{summary}\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n"
    )
}

#[derive(Default)]
struct FakeNotion {
    calls: Mutex<Vec<String>>,
    existing_uid: Mutex<Option<(String, String)>>,
}

#[async_trait]
impl Notion for FakeNotion {
    async fn ensure_target(
        &self,
        _parent: &str,
        _database_id: Option<&str>,
    ) -> Result<NotionTarget> {
        unreachable!("not part of these tests")
    }
    async fn find_by_uid(&self, _t: &NotionTarget, uid: &str) -> Result<Option<String>> {
        self.calls.lock().unwrap().push(format!("find:{uid}"));
        Ok(self
            .existing_uid
            .lock()
            .unwrap()
            .as_ref()
            .filter(|(u, _)| u == uid)
            .map(|(_, p)| p.clone()))
    }
    async fn create_page(&self, _t: &NotionTarget, f: &EventFields) -> Result<String> {
        self.calls.lock().unwrap().push(format!("create:{}", f.uid));
        Ok(format!("page-{}", f.uid))
    }
    async fn update_page(&self, _t: &NotionTarget, page: &str, f: &EventFields) -> Result<()> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("update:{page}:{}", f.summary));
        Ok(())
    }
    async fn archive_page(&self, page: &str) -> Result<()> {
        self.calls.lock().unwrap().push(format!("archive:{page}"));
        Ok(())
    }
    async fn changed_since(
        &self,
        _t: &NotionTarget,
        _since: Option<DateTime<Utc>>,
    ) -> Result<Vec<(String, EventFields, DateTime<Utc>)>> {
        Ok(vec![])
    }
}

#[derive(Default)]
struct FakeStore {
    tokens: Mutex<Vec<(String, String)>>,
    links: Mutex<Vec<Link>>,
    /// Every state a link passed through, so "wrote the row before calling
    /// Notion" is an assertion rather than a hope.
    history: Mutex<Vec<(String, LinkState)>>,
}

#[async_trait]
impl Store for FakeStore {
    async fn token(&self, c: &str) -> Result<Option<String>> {
        Ok(self
            .tokens
            .lock()
            .unwrap()
            .iter()
            .find(|(k, _)| k == c)
            .map(|(_, v)| v.clone()))
    }
    async fn set_token(&self, c: &str, t: &str) -> Result<()> {
        let mut tokens = self.tokens.lock().unwrap();
        match tokens.iter_mut().find(|(k, _)| k == c) {
            Some(slot) => slot.1 = t.to_string(),
            None => tokens.push((c.to_string(), t.to_string())),
        }
        Ok(())
    }
    async fn link_by_href(&self, _c: &str, href: &str) -> Result<Option<Link>> {
        Ok(self
            .links
            .lock()
            .unwrap()
            .iter()
            .find(|l| l.href == href)
            .cloned())
    }
    async fn link_by_uid(&self, _c: &str, uid: &str) -> Result<Option<Link>> {
        Ok(self
            .links
            .lock()
            .unwrap()
            .iter()
            .find(|l| l.uid == uid)
            .cloned())
    }
    async fn put_link(&self, link: &Link) -> Result<()> {
        self.history
            .lock()
            .unwrap()
            .push((link.href.clone(), link.state));
        let mut links = self.links.lock().unwrap();
        match links.iter_mut().find(|l| l.href == link.href) {
            Some(slot) => *slot = link.clone(),
            None => links.push(link.clone()),
        }
        Ok(())
    }
    async fn target(&self, _calendar_uri: &str) -> Result<Option<NotionTarget>> {
        Ok(None)
    }
    async fn set_target(&self, _calendar_uri: &str, _t: &NotionTarget) -> Result<()> {
        Ok(())
    }
}

fn target() -> NotionTarget {
    NotionTarget {
        data_source_id: "ds".into(),
        prop_title: "t".into(),
        prop_date: "d".into(),
        prop_notes: "n".into(),
        prop_location: "l".into(),
        prop_uid: "u".into(),
    }
}

fn change(href: &str, uid: &str, summary: &str, etag: &str) -> Change {
    Change {
        href: href.into(),
        kind: ChangeKind::Present {
            ics: ics(uid, summary),
            etag: etag.into(),
        },
    }
}

#[tokio::test]
async fn a_new_event_becomes_a_page_and_the_row_is_written_first() {
    let (notion, store, t) = (FakeNotion::default(), FakeStore::default(), target());
    let bridge = Bridge {
        calendar_uri: CAL,
        notion: &notion,
        store: &store,
        target: &t,
        log: None,
    };
    bridge
        .apply(&change("/a.ics", "u1", "Standup", "\"e1\""))
        .await
        .unwrap();

    // The order is the point. `creating` is in the store before Notion is
    // asked anything, so a crash leaves something the next pass can find.
    let history = store.history.lock().unwrap().clone();
    assert_eq!(
        history,
        vec![
            ("/a.ics".to_string(), LinkState::Creating),
            ("/a.ics".to_string(), LinkState::Linked),
        ]
    );
    let calls = notion.calls.lock().unwrap().clone();
    assert_eq!(calls, vec!["find:u1", "create:u1"]);
}

#[tokio::test]
async fn an_interrupted_create_adopts_the_page_instead_of_making_a_second() {
    // The crash this is about: the page was created, the id was never
    // stored. Without the UID on the page there is no way to tell this from
    // "not created yet", and the retry doubles the event.
    let (notion, store, t) = (FakeNotion::default(), FakeStore::default(), target());
    *notion.existing_uid.lock().unwrap() = Some(("u1".into(), "page-orphan".into()));
    store
        .put_link(&Link {
            calendar_uri: CAL.into(),
            href: "/a.ics".into(),
            uid: "u1".into(),
            notion_page_id: None,
            state: LinkState::Creating,
            etag_we_wrote: None,
            notion_edited: None,
        })
        .await
        .unwrap();

    let bridge = Bridge {
        calendar_uri: CAL,
        notion: &notion,
        store: &store,
        target: &t,
        log: None,
    };
    bridge
        .apply(&change("/a.ics", "u1", "Standup", "\"e1\""))
        .await
        .unwrap();

    let calls = notion.calls.lock().unwrap().clone();
    assert!(!calls.iter().any(|c| c.starts_with("create:")), "{calls:?}");
    assert_eq!(
        store
            .link_by_href(CAL, "/a.ics")
            .await
            .unwrap()
            .unwrap()
            .notion_page_id,
        Some("page-orphan".into())
    );
}

#[tokio::test]
async fn the_bridge_does_not_act_on_its_own_echo() {
    // A change carrying the tag the bridge itself wrote is the calendar
    // repeating what it was told. Acting on it edits Notion, which comes back
    // as a Notion change, which is written to the calendar, and round it goes.
    let (notion, store, t) = (FakeNotion::default(), FakeStore::default(), target());
    store
        .put_link(&Link {
            calendar_uri: CAL.into(),
            href: "/a.ics".into(),
            uid: "u1".into(),
            notion_page_id: Some("page-1".into()),
            state: LinkState::Linked,
            etag_we_wrote: Some("\"mine\"".into()),
            notion_edited: None,
        })
        .await
        .unwrap();

    let bridge = Bridge {
        calendar_uri: CAL,
        notion: &notion,
        store: &store,
        target: &t,
        log: None,
    };
    bridge
        .apply(&change("/a.ics", "u1", "Standup", "\"mine\""))
        .await
        .unwrap();
    assert!(notion.calls.lock().unwrap().is_empty());

    // The same event with any other tag is a real edit and must go through.
    bridge
        .apply(&change("/a.ics", "u1", "Standup moved", "\"theirs\""))
        .await
        .unwrap();
    assert_eq!(
        notion.calls.lock().unwrap().clone(),
        vec!["update:page-1:Standup moved"]
    );
}

#[tokio::test]
async fn a_deletion_archives_and_the_row_outlives_it() {
    let (notion, store, t) = (FakeNotion::default(), FakeStore::default(), target());
    let bridge = Bridge {
        calendar_uri: CAL,
        notion: &notion,
        store: &store,
        target: &t,
        log: None,
    };
    bridge
        .apply(&change("/a.ics", "u1", "Standup", "\"e1\""))
        .await
        .unwrap();
    bridge
        .apply(&Change {
            href: "/a.ics".into(),
            kind: ChangeKind::Gone,
        })
        .await
        .unwrap();

    assert!(notion
        .calls
        .lock()
        .unwrap()
        .contains(&"archive:page-u1".to_string()));
    // Kept, not deleted: the next sighting of this href has to be
    // recognisable as a revival.
    let link = store.link_by_href(CAL, "/a.ics").await.unwrap().unwrap();
    assert_eq!(link.state, LinkState::Archived);

    // A sync report keeps describing a deletion until the token moves past
    // it, so the same Gone arriving twice must not archive twice.
    notion.calls.lock().unwrap().clear();
    bridge
        .apply(&Change {
            href: "/a.ics".into(),
            kind: ChangeKind::Gone,
        })
        .await
        .unwrap();
    assert!(notion.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_deletion_for_something_never_seen_is_not_an_error() {
    let (notion, store, t) = (FakeNotion::default(), FakeStore::default(), target());
    let bridge = Bridge {
        calendar_uri: CAL,
        notion: &notion,
        store: &store,
        target: &t,
        log: None,
    };
    bridge
        .apply(&Change {
            href: "/never.ics".into(),
            kind: ChangeKind::Gone,
        })
        .await
        .unwrap();
    assert!(notion.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn an_object_with_no_event_in_it_is_skipped_not_fatal() {
    // A VTODO, or anything else with no column here. Failing the batch over
    // it would stop every other event in the same pass from syncing.
    let (notion, store, t) = (FakeNotion::default(), FakeStore::default(), target());
    let bridge = Bridge {
        calendar_uri: CAL,
        notion: &notion,
        store: &store,
        target: &t,
        log: None,
    };
    bridge
        .apply(&Change {
            href: "/t.ics".into(),
            kind: ChangeKind::Present {
                ics: "BEGIN:VCALENDAR\r\nBEGIN:VTODO\r\nUID:t1\r\nEND:VTODO\r\nEND:VCALENDAR\r\n"
                    .into(),
                etag: "\"e\"".into(),
            },
        })
        .await
        .unwrap();
    assert!(notion.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn an_error_type_exists_for_a_link_that_lost_its_page() {
    let _ = Error::Storage("x".into());
}

// ---------------------------------------------------------------------------
// The other direction. Notion is the input, the calendar is written through
// HTTP like any other client, and the loop has to stop itself.
// ---------------------------------------------------------------------------

use notion_bridge::bridge::{notion_cursor_key, pull_from_notion};
use notion_bridge::ports::Calendar;

#[derive(Default)]
struct FakeCalendar {
    objects: Mutex<Vec<(String, String, String)>>, // href, ics, etag
    puts: Mutex<Vec<(String, Option<String>)>>,    // href, if_match
}

#[async_trait]
impl Calendar for FakeCalendar {
    async fn sync(&self, _c: &str, _t: Option<&str>) -> Result<SyncBatch> {
        unreachable!()
    }
    async fn get(&self, href: &str) -> Result<Option<(String, String)>> {
        Ok(self
            .objects
            .lock()
            .unwrap()
            .iter()
            .find(|(h, _, _)| h == href)
            .map(|(_, i, e)| (i.clone(), e.clone())))
    }
    async fn put(&self, href: &str, ics: &str, if_match: Option<&str>) -> Result<String> {
        self.puts
            .lock()
            .unwrap()
            .push((href.to_string(), if_match.map(str::to_string)));
        let etag = format!("\"{}\"", ics.len());
        let mut objects = self.objects.lock().unwrap();
        match objects.iter_mut().find(|(h, _, _)| h == href) {
            Some(slot) => *slot = (href.into(), ics.into(), etag.clone()),
            None => objects.push((href.into(), ics.into(), etag.clone())),
        }
        Ok(etag)
    }
    async fn delete(&self, _href: &str, _if_match: Option<&str>) -> Result<()> {
        Ok(())
    }
}

#[derive(Default)]
struct NotionPages {
    pages: Mutex<Vec<(String, EventFields, DateTime<Utc>)>>,
}

#[async_trait]
impl Notion for NotionPages {
    async fn ensure_target(&self, _p: &str, _database_id: Option<&str>) -> Result<NotionTarget> {
        Ok(target())
    }
    async fn find_by_uid(&self, _t: &NotionTarget, _uid: &str) -> Result<Option<String>> {
        Ok(None)
    }
    async fn create_page(&self, _t: &NotionTarget, _f: &EventFields) -> Result<String> {
        unreachable!()
    }
    async fn update_page(&self, _t: &NotionTarget, _p: &str, _f: &EventFields) -> Result<()> {
        Ok(())
    }
    async fn archive_page(&self, _p: &str) -> Result<()> {
        Ok(())
    }
    async fn changed_since(
        &self,
        _t: &NotionTarget,
        since: Option<DateTime<Utc>>,
    ) -> Result<Vec<(String, EventFields, DateTime<Utc>)>> {
        Ok(self
            .pages
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, _, edited)| since.is_none_or(|s| *edited > s))
            .cloned()
            .collect())
    }
}

fn fields(uid: &str, summary: &str) -> EventFields {
    EventFields {
        uid: uid.into(),
        summary: summary.into(),
        description: String::new(),
        location: String::new(),
        start: DateTime::parse_from_rfc3339("2026-01-05T09:00:00Z")
            .unwrap()
            .with_timezone(&Utc),
        end: Some(
            DateTime::parse_from_rfc3339("2026-01-05T10:00:00Z")
                .unwrap()
                .with_timezone(&Utc),
        ),
        all_day: false,
    }
}

fn at(s: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
}

#[tokio::test]
async fn a_page_with_no_event_yet_creates_one_on_the_calendar() {
    let (notion, cal, store, t) = (
        NotionPages::default(),
        FakeCalendar::default(),
        FakeStore::default(),
        target(),
    );
    notion.pages.lock().unwrap().push((
        "page-1".into(),
        fields("notion-abc@notion-bridge", "From Notion"),
        at("2026-01-02T10:00:00Z"),
    ));

    pull_from_notion(&notion, &cal, &store, CAL, &t, None)
        .await
        .unwrap();

    let puts = cal.puts.lock().unwrap().clone();
    assert_eq!(puts.len(), 1, "{puts:?}");
    // No If-Match on a create: `If-None-Match: *` is what the client sends,
    // and the href is derived from the UID so a retry is the same request.
    assert_eq!(
        puts[0].0,
        "/calendars/alice/work/notion-abc@notion-bridge.ics"
    );
    assert_eq!(puts[0].1, None);
    let (ics, _) = cal.get(&puts[0].0).await.unwrap().unwrap();
    assert!(ics.contains("SUMMARY:From Notion"), "{ics}");

    // The watermark is Notion's own value, never this machine's clock.
    assert_eq!(
        store
            .token(&notion_cursor_key(CAL))
            .await
            .unwrap()
            .as_deref(),
        Some("2026-01-02T10:00:00+00:00")
    );
}

#[tokio::test]
async fn the_same_edit_seen_twice_is_applied_once() {
    // The overlap window deliberately re-asks, because the docs do not say
    // whether `after` includes the boundary. Re-reading must be free.
    let (notion, cal, store, t) = (
        NotionPages::default(),
        FakeCalendar::default(),
        FakeStore::default(),
        target(),
    );
    notion.pages.lock().unwrap().push((
        "page-1".into(),
        fields("notion-abc@notion-bridge", "From Notion"),
        at("2026-01-02T10:00:00Z"),
    ));

    pull_from_notion(&notion, &cal, &store, CAL, &t, None)
        .await
        .unwrap();
    pull_from_notion(&notion, &cal, &store, CAL, &t, None)
        .await
        .unwrap();

    assert_eq!(cal.puts.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn an_edit_that_changes_nothing_is_not_written_back() {
    // The echo guard for this direction, and it needs no bookkeeping. If the
    // calendar already says exactly this, the change came from the calendar.
    // Writing anyway would mint a new ETag, which the next sync would report
    // as a change, which would be pushed to Notion -- and round it goes.
    let (notion, cal, store, t) = (
        NotionPages::default(),
        FakeCalendar::default(),
        FakeStore::default(),
        target(),
    );
    let f = fields("notion-abc@notion-bridge", "Already there");
    notion
        .pages
        .lock()
        .unwrap()
        .push(("page-1".into(), f.clone(), at("2026-01-02T10:00:00Z")));

    pull_from_notion(&notion, &cal, &store, CAL, &t, None)
        .await
        .unwrap();
    assert_eq!(cal.puts.lock().unwrap().len(), 1);

    // Same content, later edit stamp: Notion was touched but nothing moved.
    notion.pages.lock().unwrap()[0].2 = at("2026-01-02T11:00:00Z");
    pull_from_notion(&notion, &cal, &store, CAL, &t, None)
        .await
        .unwrap();
    assert_eq!(
        cal.puts.lock().unwrap().len(),
        1,
        "an unchanged event must not be rewritten"
    );
}

#[tokio::test]
async fn an_existing_event_is_rewritten_in_place_and_keeps_its_rule() {
    // The reason this direction edits the stored text rather than rebuilding
    // it: Notion holds five fields, and the event holds more than five.
    let (notion, cal, store, t) = (
        NotionPages::default(),
        FakeCalendar::default(),
        FakeStore::default(),
        target(),
    );
    let uid = "notion-abc@notion-bridge";
    let original = format!(
        "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\nUID:{uid}\r\n\
DTSTAMP:20260101T000000Z\r\nDTSTART:20260105T090000Z\r\nDTEND:20260105T100000Z\r\n\
RRULE:FREQ=WEEKLY;COUNT=4\r\nSUMMARY:Old title\r\nX-MINE:keep\r\n\
BEGIN:VALARM\r\nTRIGGER:-PT15M\r\nACTION:DISPLAY\r\nEND:VALARM\r\n\
END:VEVENT\r\nEND:VCALENDAR\r\n"
    );
    let href = format!("{CAL}{uid}.ics");
    cal.objects
        .lock()
        .unwrap()
        .push((href.clone(), original, "\"old\"".into()));
    store
        .put_link(&Link {
            calendar_uri: CAL.into(),
            href: href.clone(),
            uid: uid.into(),
            notion_page_id: Some("page-1".into()),
            state: LinkState::Linked,
            etag_we_wrote: None,
            notion_edited: None,
        })
        .await
        .unwrap();
    notion.pages.lock().unwrap().push((
        "page-1".into(),
        fields(uid, "New title"),
        at("2026-01-02T10:00:00Z"),
    ));

    pull_from_notion(&notion, &cal, &store, CAL, &t, None)
        .await
        .unwrap();

    let (ics, _) = cal.get(&href).await.unwrap().unwrap();
    assert!(ics.contains("SUMMARY:New title"), "{ics}");
    for kept in ["RRULE:FREQ=WEEKLY;COUNT=4", "X-MINE:keep", "TRIGGER:-PT15M"] {
        assert!(ics.contains(kept), "lost {kept}:\n{ics}");
    }
    // Written conditionally, against the tag that was read.
    assert_eq!(
        cal.puts.lock().unwrap()[0].1.as_deref(),
        Some("\"old\""),
        "an update must not overwrite blind"
    );
}

#[tokio::test]
async fn a_page_authored_in_notion_reaches_the_calendar() {
    // The case that did not work at all: a row typed into Notion has no
    // CalDAV UID, because that column is only filled by events arriving from
    // the calendar. Without one the rewriter refuses the object and the page
    // never leaves Notion -- silently, one WARN per pass, forever.
    let (notion, cal, store, t) = (
        NotionPages::default(),
        FakeCalendar::default(),
        FakeStore::default(),
        target(),
    );
    let mut blank = fields("", "Typed straight into Notion");
    blank.uid = String::new();
    notion
        .pages
        .lock()
        .unwrap()
        .push(("page-xyz".into(), blank, at("2026-01-02T10:00:00Z")));

    pull_from_notion(&notion, &cal, &store, CAL, &t, None)
        .await
        .unwrap();

    let puts = cal.puts.lock().unwrap().clone();
    assert_eq!(puts.len(), 1, "nothing reached the calendar: {puts:?}");
    // The UID is derived from the page id, so a retry names the same
    // resource instead of creating a second event.
    assert!(
        puts[0].0.contains("notion-pagexyz@notion-bridge"),
        "{:?}",
        puts[0]
    );
    let (ics, _) = cal.get(&puts[0].0).await.unwrap().unwrap();
    assert!(ics.contains("SUMMARY:Typed straight into Notion"), "{ics}");
}

/// A 401 from Notion is its own error, not a protocol error.
///
/// This is the whole chain that tells somebody their calendar stopped: the
/// bridge is the only thing calling Notion every thirty seconds, so it is
/// the only thing that finds out, and it can only act on a refusal it can
/// tell apart. Folded into `Protocol` it was indistinguishable from a
/// malformed response -- retried forever, reported to nobody.
#[test]
fn a_refused_token_is_distinguishable_from_a_bad_response() {
    use notion_bridge::notion::api_error_for_test as api_error;
    use notion_bridge::ports::Error;
    use serde_json::json;

    let body = json!({ "code": "unauthorized", "message": "API token is invalid." });
    // Which provider, not merely that something was refused: the bridge
    // records the refusal against one of two tables and naming the wrong one
    // tells somebody the healthy grant is the broken one.
    assert!(matches!(
        api_error(401, &body),
        Error::Unauthorized(notion_bridge::ports::Provider::Notion, _)
    ));

    // The neighbours stay where they were.
    assert!(matches!(api_error(400, &body), Error::Protocol(_)));
    assert!(matches!(api_error(429, &body), Error::Transport(_)));
    assert!(matches!(api_error(503, &body), Error::Transport(_)));
}
