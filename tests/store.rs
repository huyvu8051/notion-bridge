//! `Store` against a real Postgres.
//!
//! Not against a fake: the things most likely to be wrong here are the ones a
//! fake cannot have -- `ON CONFLICT` targeting the right key, `timestamptz`
//! surviving the round trip, the single-row constraint actually constraining.

mod common;

use chrono::{TimeZone, Utc};
use notion_bridge::ports::{Error, Store};
use notion_bridge::types::{Link, LinkState, NotionTarget};

/// The collection these per-calendar rows belong to. Before migration 0002
/// `notion_target` was a singleton and needed no such thing.
const CAL: &str = "/calendars/alice/work/";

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
    assert_eq!(db.target(CAL).await.unwrap(), None);
}

#[tokio::test]
async fn target_round_trips_and_stays_one_row() {
    let db = common::db().await;

    db.set_target(CAL, &target()).await.unwrap();
    assert_eq!(db.target(CAL).await.unwrap(), Some(target()));

    // `ensure_target` runs on every start and will write the same thing
    // again, possibly with a replaced property id. The table must hold the
    // newer answer, in the one row it is allowed.
    let moved = NotionTarget {
        prop_notes: "n%5EqK2".into(),
        ..target()
    };
    db.set_target(CAL, &moved).await.unwrap();
    assert_eq!(db.target(CAL).await.unwrap(), Some(moved));

    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM notion_target")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(n, 1);
}

/// Two calendars, two Notion databases, no interference.
///
/// This replaces a test that asserted the opposite: `notion_target` used to
/// carry `CHECK (id = 1)` and that test proved a second row was refused. The
/// constraint was the thing making this bridge single-tenant, so the test
/// that guarded it had to be inverted rather than deleted -- what used to be
/// the invariant is now the bug.
#[tokio::test]
async fn each_calendar_gets_its_own_target() {
    let db = common::db().await;
    let other_cal = "/calendars/bob/personal/";
    let other = NotionTarget {
        data_source_id: "ds-bob".into(),
        ..target()
    };

    db.set_target(CAL, &target()).await.unwrap();
    db.set_target(other_cal, &other).await.unwrap();

    assert_eq!(db.target(CAL).await.unwrap(), Some(target()));
    assert_eq!(db.target(other_cal).await.unwrap(), Some(other));

    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM notion_target")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(n, 2, "both rows must exist; one would mean they collided");
}

/// Rewriting one calendar's target must not touch another's.
#[tokio::test]
async fn upserting_one_target_leaves_the_others_alone() {
    let db = common::db().await;
    let other_cal = "/calendars/bob/personal/";
    db.set_target(CAL, &target()).await.unwrap();
    db.set_target(
        other_cal,
        &NotionTarget {
            data_source_id: "ds-bob".into(),
            ..target()
        },
    )
    .await
    .unwrap();

    db.set_target(
        CAL,
        &NotionTarget {
            data_source_id: "ds-moved".into(),
            ..target()
        },
    )
    .await
    .unwrap();

    assert_eq!(
        db.target(other_cal).await.unwrap().unwrap().data_source_id,
        "ds-bob"
    );
}

/// The pre-0002 row had no calendar, because which calendar it belonged to
/// lived in an environment variable. It is adopted once, and only if it has
/// not been claimed already.
#[tokio::test]
async fn the_legacy_row_is_adopted_once_and_never_steals_another() {
    let db = common::db().await;
    sqlx::query(
        "INSERT INTO notion_target \
           (calendar_uri, data_source_id, prop_title, prop_date, prop_notes, prop_location, prop_uid) \
         VALUES (NULL, 'ds-legacy', 'a', 'b', 'c', 'd', 'e')",
    )
    .execute(&db.pool)
    .await
    .unwrap();

    assert!(db.adopt_legacy_target(CAL).await.unwrap(), "first adopt");
    assert_eq!(
        db.target(CAL).await.unwrap().unwrap().data_source_id,
        "ds-legacy"
    );

    // Idempotent, and -- more importantly -- it must not re-point a row that
    // now belongs to a calendar at some other calendar.
    assert!(
        !db.adopt_legacy_target("/calendars/bob/personal/")
            .await
            .unwrap(),
        "a second adopt has nothing to claim"
    );
    assert_eq!(
        db.target(CAL).await.unwrap().unwrap().data_source_id,
        "ds-legacy"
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

/// Two calendars must not share the Notion watermark.
///
/// The key used to be the bare constant `"notion:last-edited"`. With one
/// calendar that is correct; with two it loses edits and says nothing.
/// Whichever link finishes last writes the newest `last_edited_time` it saw,
/// and the other link's next pass asks Notion for changes *after* that --
/// skipping every edit in its own database that happened in between.
///
/// Asserted through the store rather than on the key string, because what
/// matters is that one calendar's cursor cannot be read as another's.
#[tokio::test]
async fn the_notion_cursor_is_per_calendar() {
    use notion_bridge::bridge::notion_cursor_key;

    let db = common::db().await;
    let a = "/calendars/alice/work/";
    let b = "/calendars/bob/personal/";

    db.set_token(&notion_cursor_key(a), "2026-01-01T00:00:00Z")
        .await
        .unwrap();
    db.set_token(&notion_cursor_key(b), "2026-06-01T00:00:00Z")
        .await
        .unwrap();

    assert_eq!(
        db.token(&notion_cursor_key(a)).await.unwrap().as_deref(),
        Some("2026-01-01T00:00:00Z"),
        "bob's later watermark must not have advanced alice's"
    );
    assert_eq!(
        db.token(&notion_cursor_key(b)).await.unwrap().as_deref(),
        Some("2026-06-01T00:00:00Z")
    );
}

/// The upgrade path, not the fresh-install path.
///
/// Every other test here starts from an empty schema and runs both
/// migrations together, which proves 0002 is well-formed and proves nothing
/// at all about the database that is actually deployed: that one has 0001's
/// shape, with the singleton `CHECK (id = 1)`, the `id` primary key, and a
/// row in it that decides which Notion database a live calendar writes into.
///
/// If 0002 fails against that shape the bridge crash-loops; if it succeeds
/// but drops the row, the bridge quietly creates a *second* Notion database
/// and starts writing events into it. The second is worse and would not look
/// like a migration problem.
#[tokio::test]
async fn migrating_an_old_database_keeps_its_row() {
    let db = common::db().await;

    // Put the schema back the way 0001 left it, with 0002 already applied by
    // the harness -- so this is the real "before", reconstructed.
    sqlx::raw_sql(
        "DROP TABLE IF EXISTS notion_target; \
         CREATE TABLE notion_target ( \
             id             int PRIMARY KEY DEFAULT 1 \
                 CONSTRAINT notion_target_singleton CHECK (id = 1), \
             data_source_id text NOT NULL, \
             prop_title     text NOT NULL, \
             prop_date      text NOT NULL, \
             prop_notes     text NOT NULL, \
             prop_location  text NOT NULL, \
             prop_uid       text NOT NULL \
         ); \
         INSERT INTO notion_target \
           (data_source_id, prop_title, prop_date, prop_notes, prop_location, prop_uid) \
         VALUES ('ds-live', 'title-id', 'date-id', 'notes-id', 'loc-id', 'uid-id');",
    )
    .execute(&db.pool)
    .await
    .expect("the pre-0002 shape is reconstructible");

    db.store
        .migrate()
        .await
        .expect("0002 applies to the old shape");

    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM notion_target")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(n, 1, "the live row must survive the migration");

    assert!(
        db.adopt_legacy_target(CAL).await.unwrap(),
        "the surviving row has no calendar yet and must be adopted"
    );
    assert_eq!(
        db.target(CAL).await.unwrap().unwrap().data_source_id,
        "ds-live",
        "after adoption the bridge must find the same Notion database it was \
         already writing to -- not create a new one"
    );
}
