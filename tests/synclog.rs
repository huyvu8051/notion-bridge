//! The sync log the portal reads.
//!
//! Against a real Postgres, because every interesting property here is in
//! the SQL: the `trim` subquery's `calendar_uri` filter is the only thing
//! stopping a busy calendar from evicting a quiet one's history, and that is
//! not something a mock can hold.

mod common;

use notion_bridge::synclog::{self, Action, Entry, CALENDAR_TO_NOTION, NOTION_TO_CALENDAR};

/// The portal owns this table; its migration is the source of truth. Copied
/// here rather than imported because the two services do not share a crate,
/// and a bridge test that needed the portal's build would couple them for
/// nothing.
const SCHEMA: &str = "CREATE TABLE sync_event (
    id             bigserial PRIMARY KEY,
    calendar_uri   text        NOT NULL,
    at             timestamptz NOT NULL DEFAULT now(),
    direction      text        NOT NULL,
    action         text        NOT NULL,
    summary        text,
    uid            text,
    notion_page_id text,
    detail         text
)";

async fn db() -> common::TestDb {
    let db = common::raw().await;
    sqlx::raw_sql(SCHEMA).execute(&db.pool).await.unwrap();
    db
}

async fn rows(db: &common::TestDb, calendar: &str) -> Vec<(String, String, Option<String>)> {
    use sqlx::Row;
    sqlx::query(
        "SELECT direction, action, summary FROM sync_event
          WHERE calendar_uri = $1 ORDER BY id",
    )
    .bind(calendar)
    .fetch_all(&db.pool)
    .await
    .unwrap()
    .into_iter()
    .map(|r| (r.get(0), r.get(1), r.get(2)))
    .collect()
}

#[tokio::test]
async fn a_round_trip_reads_as_four_lines() {
    // What the log is for: following one event across both directions.
    let db = db().await;
    let cal = "/calendars/u11/work/";

    for (dir, action, summary) in [
        (CALENDAR_TO_NOTION, Action::Created, "Standup"),
        (NOTION_TO_CALENDAR, Action::Updated, "Standup (moved)"),
        (CALENDAR_TO_NOTION, Action::Updated, "Standup (moved)"),
        (CALENDAR_TO_NOTION, Action::Deleted, "Standup (moved)"),
    ] {
        synclog::record(
            Some(&db.pool),
            cal,
            dir,
            action,
            Entry {
                summary: Some(summary),
                uid: Some("ev1"),
                ..Default::default()
            },
        )
        .await;
    }

    let got = rows(&db, cal).await;
    assert_eq!(got.len(), 4, "{got:?}");
    assert_eq!(got[0].0, CALENDAR_TO_NOTION);
    assert_eq!(got[0].1, "created");
    assert_eq!(got[1].0, NOTION_TO_CALENDAR);
    assert_eq!(got[3].1, "deleted");
}

#[tokio::test]
async fn trimming_one_calendar_leaves_another_alone() {
    // The property the `calendar_uri` filter inside the subquery exists for.
    // Without it, trimming a busy calendar deletes every row belonging to a
    // quiet one -- silently, and only visible as "my log is empty".
    let db = db().await;
    let busy = "/calendars/u11/busy/";
    let quiet = "/calendars/u11/quiet/";

    for i in 0..10 {
        synclog::record(
            Some(&db.pool),
            busy,
            CALENDAR_TO_NOTION,
            Action::Updated,
            Entry {
                summary: Some(&format!("busy {i}")),
                ..Default::default()
            },
        )
        .await;
    }
    synclog::record(
        Some(&db.pool),
        quiet,
        CALENDAR_TO_NOTION,
        Action::Created,
        Entry {
            summary: Some("the only one"),
            ..Default::default()
        },
    )
    .await;

    synclog::trim(Some(&db.pool), busy, 3).await;

    assert_eq!(rows(&db, busy).await.len(), 3, "kept the wrong count");
    assert_eq!(
        rows(&db, quiet).await.len(),
        1,
        "trimming one calendar took another's history"
    );
}

#[tokio::test]
async fn trimming_keeps_the_newest() {
    let db = db().await;
    let cal = "/calendars/u11/work/";
    for i in 0..5 {
        synclog::record(
            Some(&db.pool),
            cal,
            CALENDAR_TO_NOTION,
            Action::Updated,
            Entry {
                summary: Some(&format!("e{i}")),
                ..Default::default()
            },
        )
        .await;
    }
    synclog::trim(Some(&db.pool), cal, 2).await;

    let got = rows(&db, cal).await;
    let names: Vec<_> = got.iter().map(|r| r.2.clone().unwrap()).collect();
    assert_eq!(names, vec!["e3", "e4"], "kept the oldest instead");
}

#[tokio::test]
async fn without_a_pool_nothing_happens_and_nothing_panics() {
    // How the bridge runs from the environment, with no portal behind it.
    // The log describes the work; its absence must not touch the work.
    synclog::record(
        None,
        "/calendars/u11/work/",
        CALENDAR_TO_NOTION,
        Action::Created,
        Entry::default(),
    )
    .await;
    synclog::trim(None, "/calendars/u11/work/", 10).await;
}

#[tokio::test]
async fn a_failure_to_log_is_not_a_failure_to_sync() {
    // The table is missing entirely -- the portal has not migrated yet, say.
    // `record` must warn and return, not propagate.
    let db = common::raw().await; // no sync_event table
    synclog::record(
        Some(&db.pool),
        "/calendars/u11/work/",
        NOTION_TO_CALENDAR,
        Action::Updated,
        Entry {
            summary: Some("Standup"),
            ..Default::default()
        },
    )
    .await;
}
