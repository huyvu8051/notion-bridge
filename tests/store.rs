//! `Store` against a real Postgres.
//!
//! Not against a fake: the things most likely to be wrong here are the ones a
//! fake cannot have -- `ON CONFLICT` targeting the right key, `timestamptz`
//! surviving the round trip, the single-row constraint actually constraining.

mod common;

use chrono::{TimeZone, Utc};
use notion_bridge::ports::{Error, Store};
use notion_bridge::types::{Link, LinkState, NotionTarget};

fn target() -> NotionTarget {
    NotionTarget {
        data_source_id: "ds_7f3c".into(),
        prop_title: "title".into(),
        prop_date: "%3AJ%7Cl".into(),
        prop_notes: "n%5EqK".into(),
        prop_location: "loc%21".into(),
        prop_uid: "uid%3F".into(),
    }
}

#[tokio::test]
async fn token_is_absent_before_anything_is_stored() {
    let db = common::db().await;
    assert_eq!(db.token("/calendars/huy/work/").await.unwrap(), None);
}

#[tokio::test]
async fn token_round_trips_and_the_second_write_wins() {
    let db = common::db().await;
    let coll = "/calendars/huy/work/";

    db.set_token(coll, "http://sabre.io/ns/sync/7")
        .await
        .unwrap();
    assert_eq!(
        db.token(coll).await.unwrap().as_deref(),
        Some("http://sabre.io/ns/sync/7")
    );

    // Upsert, not insert: the same collection is written on every batch.
    db.set_token(coll, "http://sabre.io/ns/sync/8")
        .await
        .unwrap();
    assert_eq!(
        db.token(coll).await.unwrap().as_deref(),
        Some("http://sabre.io/ns/sync/8")
    );

    // And one collection's token is not another's.
    assert_eq!(db.token("/calendars/huy/personal/").await.unwrap(), None);
}

#[tokio::test]
async fn link_is_absent_before_anything_is_stored() {
    let db = common::db().await;
    assert_eq!(
        db.link_by_href("/calendars/huy/work/", "/calendars/huy/work/ev1.ics")
            .await
            .unwrap(),
        None
    );
}

#[tokio::test]
async fn link_upserts_and_reads_back_whole() {
    let db = common::db().await;

    // The shape a create starts in: row written before the Notion call, so
    // there is no page id yet.
    let creating = Link {
        calendar_uri: "/calendars/huy/work/".into(),
        href: "/calendars/huy/work/ev1.ics".into(),
        uid: "ev1".into(),
        notion_page_id: None,
        state: LinkState::Creating,
        etag_we_wrote: None,
        notion_edited: None,
    };
    db.put_link(&creating).await.unwrap();
    assert_eq!(
        db.link_by_href("/calendars/huy/work/", "/calendars/huy/work/ev1.ics")
            .await
            .unwrap(),
        Some(creating.clone())
    );

    // ...and the shape it ends in once Notion has answered. Same key, so this
    // must replace rather than duplicate or fail.
    let linked = Link {
        notion_page_id: Some("2a1f0e6d-0000-8000-a000-000000000001".into()),
        state: LinkState::Linked,
        etag_we_wrote: Some("\"etag-42\"".into()),
        notion_edited: Some(Utc.with_ymd_and_hms(2026, 11, 25, 9, 30, 0).unwrap()),
        ..creating.clone()
    };
    db.put_link(&linked).await.unwrap();
    assert_eq!(
        db.link_by_href("/calendars/huy/work/", "/calendars/huy/work/ev1.ics")
            .await
            .unwrap(),
        Some(linked)
    );

    // One row, not two.
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM event_link")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(n, 1);

    // The same UID in a different calendar is a different link.
    assert_eq!(
        db.link_by_href("/calendars/huy/personal/", "/calendars/huy/work/ev1.ics")
            .await
            .unwrap(),
        None
    );
}

#[tokio::test]
async fn every_link_state_round_trips() {
    let db = common::db().await;
    for (i, state) in [LinkState::Creating, LinkState::Linked, LinkState::Archived]
        .into_iter()
        .enumerate()
    {
        let link = Link {
            calendar_uri: "/calendars/huy/work/".into(),
            href: format!("/calendars/huy/work/ev{i}.ics"),
            uid: format!("ev{i}"),
            notion_page_id: Some(format!("page-{i}")),
            state,
            etag_we_wrote: Some(format!("\"e{i}\"")),
            notion_edited: None,
        };
        db.put_link(&link).await.unwrap();
        let back = db
            .link_by_href(&link.calendar_uri, &link.href)
            .await
            .unwrap();
        assert_eq!(back, Some(link), "state {state:?} did not survive");
    }
}

/// A state the code does not know is an error on read, never a default. This
/// has to go behind the table's `CHECK`, which is the other half of the same
/// rule; dropping it in this test's private schema affects nothing else.
#[tokio::test]
async fn an_unknown_state_in_the_table_is_an_error() {
    let db = common::db().await;
    sqlx::raw_sql("ALTER TABLE event_link DROP CONSTRAINT event_link_state_known")
        .execute(&db.pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO event_link (calendar_uri, href, uid, state) VALUES ($1, $2, $3, $4)")
        .bind("/calendars/huy/work/")
        .bind("/calendars/huy/work/ev1.ics")
        .bind("ev1")
        .bind("Linked") // right word, wrong case: a plausible future typo
        .execute(&db.pool)
        .await
        .unwrap();

    let err = db
        .link_by_href("/calendars/huy/work/", "/calendars/huy/work/ev1.ics")
        .await
        .expect_err("an uninterpretable row must not read back as a Link");
    assert!(matches!(err, Error::Storage(_)), "got {err:?}");
    assert!(err.to_string().contains("Linked"), "got {err}");
}

#[tokio::test]
async fn target_is_absent_before_anything_is_stored() {
    let db = common::db().await;
    assert_eq!(db.target().await.unwrap(), None);
}

#[tokio::test]
async fn target_round_trips_and_stays_one_row() {
    let db = common::db().await;

    db.set_target(&target()).await.unwrap();
    assert_eq!(db.target().await.unwrap(), Some(target()));

    // `ensure_target` runs on every start and will write the same thing
    // again, possibly with a replaced property id. The table must hold the
    // newer answer, in the one row it is allowed.
    let moved = NotionTarget {
        prop_notes: "n%5EqK2".into(),
        ..target()
    };
    db.set_target(&moved).await.unwrap();
    assert_eq!(db.target().await.unwrap(), Some(moved));

    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM notion_target")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(n, 1);
}

/// The single-row table is single-row because the schema says so, not because
/// every caller remembers to pass `1`.
#[tokio::test]
async fn a_second_target_row_is_refused() {
    let db = common::db().await;
    db.set_target(&target()).await.unwrap();
    let err = sqlx::query(
        "INSERT INTO notion_target \
           (id, data_source_id, prop_title, prop_date, prop_notes, prop_location, prop_uid) \
         VALUES (2, 'other', 'a', 'b', 'c', 'd', 'e')",
    )
    .execute(&db.pool)
    .await
    .expect_err("id = 2 must violate the singleton check");
    assert!(
        err.to_string().contains("notion_target_singleton"),
        "got {err}"
    );
}

/// The migration runs in full on every process start, so running it twice has
/// to be as good as running it once.
///
/// This fails the moment an `IF NOT EXISTS` is dropped from `0001_init.sql`:
/// the second pass raises `42P07 relation already exists`, which is precisely
/// the error that crash-looped caldav-rs's first deployment.
#[tokio::test]
async fn the_migration_runs_twice_on_the_same_schema() {
    let db = common::raw().await;

    db.store.migrate().await.expect("first migration");
    db.store
        .migrate()
        .await
        .expect("second migration -- an IF NOT EXISTS is missing from 0001_init.sql");

    // And the result is still a working store rather than merely a quiet one.
    db.set_token("/calendars/huy/work/", "tok").await.unwrap();
    assert_eq!(
        db.token("/calendars/huy/work/").await.unwrap().as_deref(),
        Some("tok")
    );

    let tables: Vec<String> = sqlx::query_scalar(
        "SELECT tablename FROM pg_tables WHERE schemaname = $1 ORDER BY tablename",
    )
    .bind(&db.schema)
    .fetch_all(&db.pool)
    .await
    .unwrap();
    assert_eq!(tables, ["event_link", "notion_target", "sync_cursor"]);
}

/// `migrate` really does take the advisory lock, and really does wait.
///
/// The obvious test -- start four migrations at once and check none fails --
/// was written first and deleted: it passes with the lock removed. The race
/// window is a few hundred microseconds and nothing local loses it. So this
/// holds the lock from outside instead and watches the migration block on it,
/// which is deterministic and names the exact lock id the code uses.
#[test]
fn the_migration_waits_on_the_advisory_lock() {
    use sqlx::Connection;
    use std::sync::mpsc::RecvTimeoutError;
    use std::time::Duration;

    let rt = tokio::runtime::Runtime::new().unwrap();
    let db = rt.block_on(common::raw());

    // Stands in for the replica that got there first: a session-level hold on
    // the same lock, on a connection of its own.
    let mut holder = rt
        .block_on(sqlx::PgConnection::connect(&common::database_url()))
        .unwrap();
    rt.block_on(
        sqlx::query("SELECT pg_advisory_lock($1)")
            .bind(notion_bridge::store::MIGRATION_LOCK)
            .execute(&mut holder),
    )
    .unwrap();

    let store = db.store.clone();
    let (tx, rx) = std::sync::mpsc::channel();
    let replica = std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        tx.send(rt.block_on(store.migrate())).ok();
    });

    match rx.recv_timeout(Duration::from_millis(750)) {
        Err(RecvTimeoutError::Timeout) => {}
        other => panic!("migration did not wait for the lock: {other:?}"),
    }

    rt.block_on(
        sqlx::query("SELECT pg_advisory_unlock($1)")
            .bind(notion_bridge::store::MIGRATION_LOCK)
            .execute(&mut holder),
    )
    .unwrap();

    rx.recv_timeout(Duration::from_secs(30))
        .expect("migration must proceed once the lock is free")
        .expect("migration must succeed");
    replica.join().unwrap();

    let tables: i64 = rt
        .block_on(
            sqlx::query_scalar("SELECT count(*) FROM pg_tables WHERE schemaname = $1")
                .bind(&db.schema)
                .fetch_one(&db.pool),
        )
        .unwrap();
    assert_eq!(tables, 3);
}
