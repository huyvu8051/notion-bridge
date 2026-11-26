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
    async fn ensure_target(&self, _parent: &str) -> Result<NotionTarget> {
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
    links: Mutex<Vec<Link>>,
    /// Every state a link passed through, so "wrote the row before calling
    /// Notion" is an assertion rather than a hope.
    history: Mutex<Vec<(String, LinkState)>>,
}

#[async_trait]
impl Store for FakeStore {
    async fn token(&self, _c: &str) -> Result<Option<String>> {
        Ok(None)
    }
    async fn set_token(&self, _c: &str, _t: &str) -> Result<()> {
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
    async fn target(&self) -> Result<Option<NotionTarget>> {
        Ok(None)
    }
    async fn set_target(&self, _t: &NotionTarget) -> Result<()> {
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
