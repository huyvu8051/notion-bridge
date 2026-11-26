//! The properties no single component can be wrong about on its own.
//!
//! `src/` has 101 unit tests and every one of them fakes both ends. That is
//! not a criticism of them -- a fake is how you test the echo rule at all --
//! but it does mean they can only ever check that the bridge agrees with the
//! test's own idea of what a calendar and a workspace do. The interesting
//! failures are the ones where the two ends disagree with *each other*: a tag
//! that is not derived from content after all, a rewrite that is not the
//! identity, a watermark that lands half a second early. Nothing with a fake
//! on both sides can see any of those.
//!
//! So both ends here are real in the only sense that matters:
//!
//! - the calendar is a `caldav-rs` process on a socket, with its own Postgres
//!   database, reached through the bridge's own `CaldavClient` over HTTP;
//! - Notion is a mock on a socket -- it has to be, nothing may touch a real
//!   workspace -- reached through the bridge's own `NotionClient` over
//!   `reqwest`, speaking the 2025-09-03 shapes. See the header of
//!   `tests/harness/mock_notion.rs` for why the existing `mock-notion` in
//!   `notion-caldav-saas-stg` cannot serve this bridge.
//!
//! Every test carries an `expect:` tag, borrowed from the k6 suite next door:
//!
//!   expect:holds    -- the invariant is a guarantee. A failure is a bug.
//!   expect:current  -- the assertion describes what the bridge does today,
//!                      and what it does today is not what you would want. It
//!                      is pinned rather than hidden, because the deployment
//!                      is shaped around it.
//!
//! Running:
//!
//! ```text
//! PGPASSWORD=bench psql -h 127.0.0.1 -p 55432 -U postgres \
//!     -c "CREATE DATABASE bridge_store"
//! cd /Users/huyvu8051/projects/caldav-rs && cargo build --release
//! DATABASE_URL=postgres://postgres:bench@127.0.0.1:55432/bridge_store \
//!     cargo test --test invariants -- --nocapture
//! ```
//!
//! Each test makes a Postgres database for the calendar and a schema for the
//! bridge, and drops both however it ends.

mod common;
mod harness;

use std::time::Duration;

use chrono::Utc;
use harness::{dateless_vevent, vevent, vtodo, Harness};
use notion_bridge::bridge::OVERLAP;
use notion_bridge::ports::{Calendar, Error, Notion, Store};

// ===========================================================================
// 1. No sync loop
// ===========================================================================

/// expect:holds
///
/// The k6 suite next door states this as "request count stable while idle".
/// A poll can never have a flat request count -- asking is the whole job --
/// so the statement that survives translation is: an idle pass costs the same
/// every time, and it writes nothing. A loop shows up as either number
/// climbing.
#[tokio::test]
async fn nothing_changing_means_nothing_written() {
    let h = Harness::start().await;
    let uid = "quiet-1@example.test";
    h.phone
        .put(
            &h.href("quiet-1"),
            &vevent(uid, "Standup", "20260310T090000Z", "20260310T093000Z"),
        )
        .await;

    // Settle: one pass each way turns the event into a page and then decides
    // the page needs nothing doing to it.
    h.calendar_pass().await.expect("the first pass applies it");
    h.notion_pass().await.expect("the first pull settles it");
    assert!(h.page_for(uid).await.is_some(), "the event became a page");

    h.mock.reset_stats().await;
    let before = h.calendar.counts.snapshot();
    let mut per_pass = Vec::new();

    for _ in 0..4 {
        let at_start = h.mock.stats().await.requests;
        h.both().await.expect("an idle pass must not fail");
        per_pass.push(h.mock.stats().await.requests - at_start);
    }

    let stats = h.mock.stats().await;
    assert_eq!(stats.writes(), 0, "an idle pass wrote to Notion: {stats:?}");
    // Counted from after the event settled, not from zero: settling it costs
    // one calendar PUT that it should not, which is
    // `the_first_pull_rewrites_an_event_nothing_changed_about` below.
    assert_eq!(
        (
            h.calendar
                .counts
                .puts
                .load(std::sync::atomic::Ordering::SeqCst),
            h.calendar
                .counts
                .deletes
                .load(std::sync::atomic::Ordering::SeqCst),
        ),
        (before.2, before.3),
        "an idle pass wrote to the calendar"
    );
    assert!(
        per_pass.windows(2).all(|w| w[0] == w[1]),
        "the cost of an idle pass is not constant: {per_pass:?} -- \
         something is accumulating work"
    );
    assert_eq!(
        per_pass[0], 1,
        "an idle round trip should be exactly one Notion request (the poll), was {}",
        per_pass[0]
    );
}

/// expect:holds
///
/// The other half, and the one that actually loops if it is wrong: a change
/// the bridge *wrote* must not come back to it as work. Notion is edited, the
/// bridge writes the calendar, and the calendar then reports that write as a
/// change -- which must be recognised as an echo and dropped rather than
/// pushed back to Notion.
#[tokio::test]
async fn a_change_the_bridge_wrote_does_not_come_back_as_work() {
    let h = Harness::start().await;
    let uid = "echo-1@example.test";
    let href = h.href("echo-1");
    h.phone
        .put(
            &href,
            &vevent(uid, "Before", "20260311T090000Z", "20260311T100000Z"),
        )
        .await;
    h.both().await.expect("the event settles");
    let page = h.page_for(uid).await.expect("a page exists");

    // A person edits the page in Notion.
    h.mock.edit_title(&page.id, "After", Utc::now()).await;
    h.mock.reset_stats().await;
    let puts_before = h
        .calendar
        .counts
        .puts
        .load(std::sync::atomic::Ordering::SeqCst);

    h.notion_pass()
        .await
        .expect("the edit reaches the calendar");
    assert_eq!(
        h.calendar
            .counts
            .puts
            .load(std::sync::atomic::Ordering::SeqCst),
        puts_before + 1,
        "the Notion edit should have been written to the calendar exactly once"
    );
    assert_eq!(
        h.phone.property(&href, "SUMMARY").await.as_deref(),
        Some("After"),
        "the calendar should hold the edited summary"
    );

    // Now the calendar reports that write back. It must be dropped.
    h.mock.reset_stats().await;
    h.calendar_pass().await.expect("the echo pass succeeds");
    let after_echo = h.mock.stats().await;
    assert_eq!(
        after_echo.writes(),
        0,
        "the bridge pushed its own write back to Notion: {after_echo:?}"
    );

    // And round again, several times, with nothing changing in between.
    h.mock.reset_stats().await;
    let puts_now = h
        .calendar
        .counts
        .puts
        .load(std::sync::atomic::Ordering::SeqCst);
    for _ in 0..4 {
        h.both().await.expect("the loop must settle");
    }
    let settled = h.mock.stats().await;
    assert_eq!(
        settled.writes(),
        0,
        "Notion kept being written: {settled:?}"
    );
    assert_eq!(
        h.calendar
            .counts
            .puts
            .load(std::sync::atomic::Ordering::SeqCst),
        puts_now,
        "the calendar kept being written"
    );
    assert_eq!(
        settled.requests, 4,
        "four idle round trips should be four Notion requests, were {}",
        settled.requests
    );
}

// ===========================================================================
// 2. Nothing lost under a crash
// ===========================================================================

/// expect:holds
///
/// The ordering in `sync_once` -- apply, *then* store the token -- exists for
/// exactly one instant, and this is it. The change is applied and the process
/// dies before the token moves. The next pass must see the same batch again
/// and must not apply it twice.
#[tokio::test]
async fn a_crash_between_applying_and_storing_the_token_loses_nothing() {
    let h = Harness::start().await;
    let uid = "crash-token@example.test";
    h.phone
        .put(
            &h.href("crash-token"),
            &vevent(uid, "Retro", "20260312T140000Z", "20260312T150000Z"),
        )
        .await;
    assert_eq!(h.token().await, None, "nothing has been synced yet");

    let err = h
        .calendar_pass_with(&h.db.store, true)
        .await
        .expect_err("the pass dies after applying");
    assert!(matches!(err, Error::Storage(_)), "{err:?}");

    // Applied.
    let page = h
        .page_for(uid)
        .await
        .expect("the change was applied before the crash");
    assert_eq!(h.title_of(&page), "Retro");
    // And not recorded as done.
    assert_eq!(
        h.token().await,
        None,
        "the token moved on a pass that failed; the batch is now lost"
    );
    assert_eq!(h.mock.stats().await.creates, 1);

    // The replay.
    let applied = h.calendar_pass().await.expect("the replay succeeds");
    assert_eq!(applied, 1, "the same change comes back");
    assert!(
        h.token().await.is_some(),
        "a clean pass stores the token it was given"
    );
    assert_eq!(
        h.mock.stats().await.creates,
        1,
        "the replay created a second page; the change was applied twice"
    );
    assert_eq!(
        h.mock.live_pages_with_uid(&h.target, uid).await.len(),
        1,
        "exactly one page carries this UID"
    );
}

/// expect:holds
///
/// The narrower gap, and the one the `creating` row exists for: Notion made
/// the page and the process died before the bridge wrote down its id. Notion
/// has no idempotency key, so the only way back from here is to ask it
/// whether a page with this UID already exists -- which is why `CalDAV UID`
/// is a column of its own rather than packed into the notes.
#[tokio::test]
async fn a_crash_between_creating_the_page_and_storing_its_id_does_not_duplicate_it() {
    let h = Harness::start().await;
    let uid = "crash-create@example.test";
    let href = h.href("crash-create");
    h.phone
        .put(
            &href,
            &vevent(uid, "Planning", "20260313T100000Z", "20260313T110000Z"),
        )
        .await;

    let crashing = harness::CrashStore::new(&h.db.store);
    crashing.crash_before_storing_the_page_id();
    let err = h
        .calendar_pass_with(&crashing, false)
        .await
        .expect_err("the pass dies before the page id is stored");
    assert!(matches!(err, Error::Storage(_)), "{err:?}");

    assert_eq!(
        h.mock.stats().await.creates,
        1,
        "Notion made the page before the crash"
    );
    let link =
        h.db.store
            .link_by_href(&h.collection, &href)
            .await
            .expect("a read")
            .expect("the trace was written before the API call");
    assert_eq!(
        link.state,
        notion_bridge::types::LinkState::Creating,
        "the row must still say a page is being created"
    );
    assert_eq!(
        link.notion_page_id, None,
        "the page id is exactly what was lost"
    );

    // The recovery: find the orphan by UID and adopt it.
    h.calendar_pass().await.expect("the replay succeeds");
    assert_eq!(
        h.mock.stats().await.creates,
        1,
        "the replay created a second page for the same event"
    );
    let pages = h.mock.live_pages_with_uid(&h.target, uid).await;
    assert_eq!(pages.len(), 1, "exactly one page carries this UID");
    let link =
        h.db.store
            .link_by_href(&h.collection, &href)
            .await
            .expect("a read")
            .expect("the row is still there");
    assert_eq!(link.state, notion_bridge::types::LinkState::Linked);
    assert_eq!(
        link.notion_page_id.as_deref(),
        Some(pages[0].id.as_str()),
        "the adopted page is the one the row now points at"
    );
}

// ===========================================================================
// 3. Two edits inside one second
// ===========================================================================

/// expect:holds
///
/// `OVERLAP` is five seconds of deliberate re-reading, and it is there
/// because the Notion docs say the comparison is made to millisecond
/// precision but never say whether `after` includes the boundary. The mock
/// takes the strict reading -- `after` is exclusive -- because that is the
/// reading that loses an edit, and a test against the generous one would
/// prove nothing.
///
/// Two shapes, both inside one second:
///
/// - two edits with timestamps a few hundred milliseconds apart, with a pass
///   in between, so the watermark lands between them;
/// - two edits with *identical* timestamps, with a pass in between, which is
///   where an exclusive `after` and no overlap drops the second one forever.
#[tokio::test]
async fn two_edits_inside_one_second_are_both_seen() {
    let h = Harness::start().await;
    let (uid_a, uid_b) = ("sec-a@example.test", "sec-b@example.test");
    let (href_a, href_b) = (h.href("sec-a"), h.href("sec-b"));
    h.phone
        .put(
            &href_a,
            &vevent(uid_a, "A", "20260314T090000Z", "20260314T100000Z"),
        )
        .await;
    h.phone
        .put(
            &href_b,
            &vevent(uid_b, "B", "20260314T110000Z", "20260314T120000Z"),
        )
        .await;
    h.both().await.expect("both events settle");
    let a = h.page_for(uid_a).await.expect("A has a page");
    let b = h.page_for(uid_b).await.expect("B has a page");

    // Timestamps are taken from the watermark rather than from this
    // machine's clock, which is the same rule the bridge follows and for the
    // same reason: an edit stamped before the watermark is an edit the
    // watermark will not move for, and a test that staged one would be
    // measuring its own fixture.
    let step = |t: chrono::DateTime<Utc>, ms: i64| t + chrono::Duration::milliseconds(ms);

    // --- a few hundred milliseconds apart -------------------------------
    let t1 = step(
        harness::at(&h.watermark().await.expect("a watermark")),
        1000,
    );
    h.mock.edit_title(&a.id, "A sooner", t1).await;
    h.notion_pass().await.expect("the first edit arrives");
    assert_eq!(
        h.phone.property(&href_a, "SUMMARY").await.as_deref(),
        Some("A sooner")
    );
    assert_eq!(
        h.watermark().await,
        Some(t1.to_rfc3339()),
        "the watermark is Notion's own value, not this machine's clock"
    );

    h.mock.edit_title(&b.id, "B later", step(t1, 300)).await;
    h.notion_pass().await.expect("the second edit arrives");
    assert_eq!(
        h.phone.property(&href_b, "SUMMARY").await.as_deref(),
        Some("B later"),
        "the second edit landed 300ms after the watermark and was skipped"
    );
    assert_eq!(h.watermark().await, Some(step(t1, 300).to_rfc3339()));

    // --- the same instant, exactly --------------------------------------
    // This is the one `OVERLAP` is for. The watermark lands *on* the first
    // edit, and the second carries the same `last_edited_time`. With an
    // exclusive `after` and no overlap, the second is behind the window from
    // the moment it is made and never comes out again.
    let t2 = step(t1, 1300);
    h.mock.edit_title(&a.id, "A again", t2).await;
    h.notion_pass()
        .await
        .expect("the first of the pair arrives");
    assert_eq!(
        h.watermark().await,
        Some(t2.to_rfc3339()),
        "the watermark sits exactly on the first of the two edits"
    );

    h.mock.edit_title(&b.id, "B again", t2).await;
    h.notion_pass()
        .await
        .expect("the second of the pair arrives");
    assert_eq!(
        h.phone.property(&href_b, "SUMMARY").await.as_deref(),
        Some("B again"),
        "an edit sharing its timestamp with the watermark was dropped -- \
         which is the whole reason OVERLAP exists"
    );
    assert_eq!(
        h.phone.property(&href_a, "SUMMARY").await.as_deref(),
        Some("A again"),
        "and the first of the pair is still what it was"
    );
}

// ===========================================================================
// 4. The same edit replayed
// ===========================================================================

/// expect:holds
///
/// The overlap window re-reads on purpose, so re-reading has to be free. Not
/// "harmless": free. A re-read that costs a calendar write mints a new ETag,
/// which the calendar direction then reports as a change, which is the loop
/// invariant 1 is about -- so this one and that one are the same property
/// seen from two sides.
#[tokio::test]
async fn the_same_edit_replayed_is_applied_once() {
    let h = Harness::start().await;
    let uid = "replay@example.test";
    let href = h.href("replay");
    h.phone
        .put(
            &href,
            &vevent(uid, "Before", "20260315T090000Z", "20260315T100000Z"),
        )
        .await;
    h.both().await.expect("the event settles");
    let page = h.page_for(uid).await.expect("a page exists");

    h.mock.edit_title(&page.id, "Edited once", Utc::now()).await;
    h.notion_pass().await.expect("the edit arrives");

    // The window really does hand it back: ask the same question the next
    // pass will ask, and find the page in the answer.
    let since = harness::at(&h.watermark().await.expect("a watermark")) - OVERLAP;
    let replayed = h
        .notion
        .changed_since(&h.target, Some(since))
        .await
        .expect("the query answers");
    assert!(
        replayed.iter().any(|(id, _, _)| id == &page.id),
        "the overlap window did not re-read the page, so this test proves nothing"
    );

    let (_, gets, puts, deletes) = h.calendar.counts.snapshot();
    h.mock.reset_stats().await;
    for _ in 0..3 {
        h.notion_pass().await.expect("a replayed pass succeeds");
    }
    let after = h.calendar.counts.snapshot();
    assert_eq!(
        (after.1, after.2, after.3),
        (gets, puts, deletes),
        "re-reading the same edit touched the calendar"
    );
    assert_eq!(
        h.mock.stats().await.writes(),
        0,
        "re-reading the same edit wrote to Notion"
    );
    assert_eq!(
        h.phone.property(&href, "SUMMARY").await.as_deref(),
        Some("Edited once")
    );
}

// ===========================================================================
// 5. Delete, then re-create the same href
// ===========================================================================

/// expect:holds
///
/// An archive is reversible and the bridge does not reverse it. A UID coming
/// back after its page was trashed is a new page, not an edit to the one in
/// the bin -- which is only true if a data source query withholds trashed
/// pages, so this is as much a test of that assumption as of the bridge.
#[tokio::test]
async fn a_deletion_then_a_recreation_of_the_same_href_is_a_new_page() {
    let h = Harness::start().await;
    let uid = "revived@example.test";
    let href = h.href("revived");

    h.phone
        .put(
            &href,
            &vevent(uid, "First life", "20260316T090000Z", "20260316T100000Z"),
        )
        .await;
    h.calendar_pass().await.expect("the event becomes a page");
    let first = h.page_for(uid).await.expect("a page exists");

    h.phone.delete(&href).await;
    h.calendar_pass().await.expect("the deletion is applied");
    let trashed = h
        .mock
        .page(&first.id)
        .await
        .expect("the page is still there");
    assert!(trashed.in_trash, "a delete archives rather than deletes");
    assert!(
        h.page_for(uid).await.is_none(),
        "no live page carries the UID any more"
    );
    let link =
        h.db.store
            .link_by_href(&h.collection, &href)
            .await
            .expect("a read")
            .expect("the row stays so a revival is recognisable");
    assert_eq!(link.state, notion_bridge::types::LinkState::Archived);

    // The same href, the same UID, a new event.
    h.phone
        .put(
            &href,
            &vevent(uid, "Second life", "20260317T090000Z", "20260317T100000Z"),
        )
        .await;
    h.calendar_pass().await.expect("the revival is applied");

    let second = h.page_for(uid).await.expect("a live page again");
    assert_ne!(
        second.id, first.id,
        "the archived page was fished out of the bin and updated in place"
    );
    assert_eq!(h.title_of(&second), "Second life");
    assert!(
        h.mock.page(&first.id).await.expect("still there").in_trash,
        "the first page must stay in the bin"
    );
    assert_eq!(
        h.mock.pages_with_uid(&h.target, uid).await.len(),
        2,
        "one in the bin, one live"
    );
    assert_eq!(h.mock.stats().await.creates, 2);
}

// ===========================================================================
// 6. Two passes at once
// ===========================================================================

/// expect:current
///
/// Not a guarantee -- a finding, pinned.
///
/// `create` is check-then-act: ask Notion whether a page with this UID exists,
/// and make one if it does not. Nothing holds a lock across those two steps,
/// and Notion has no idempotency key to make the second create a no-op. Two
/// passes overlapping on the same new event therefore make two pages, and the
/// store's `UNIQUE (calendar_uri, uid)` does not help because both passes are
/// writing the *same* row, not two.
///
/// The mock is made slow to answer `find_by_uid` so the window is wide enough
/// to hit every time instead of once a fortnight in production. The window is
/// real at any width.
///
/// This is the reason the deployment is one replica, and it is written down
/// as an assertion rather than a comment so that fixing it has to come back
/// through here.
#[tokio::test]
async fn two_passes_at_once_make_two_pages_which_is_why_there_is_one_replica() {
    let h = Harness::start().await;
    let uid = "race@example.test";
    h.phone
        .put(
            &h.href("race"),
            &vevent(uid, "Contended", "20260318T090000Z", "20260318T100000Z"),
        )
        .await;

    // Staggered by 100ms inside a 400ms answer, which pins one interleaving
    // out of the several this race has. The second pass writes its `creating`
    // row after the first has committed one -- so this is purely the
    // check-then-act window, not the row-level race that
    // `four_passes_at_once_make_four_pages` also reaches.
    h.mock.set_query_delay(Duration::from_millis(400)).await;
    let (left, right) = tokio::join!(h.calendar_pass(), async {
        tokio::time::sleep(Duration::from_millis(100)).await;
        h.calendar_pass().await
    });
    h.mock.set_query_delay(Duration::ZERO).await;
    left.expect("the first pass succeeds");
    right.expect("the second pass succeeds");

    let pages = h.mock.live_pages_with_uid(&h.target, uid).await;
    assert_eq!(
        pages.len(),
        2,
        "the race did not reproduce this time -- it is still there; widen the \
         delay rather than deleting the test (found {} pages)",
        pages.len()
    );
    assert_eq!(h.mock.stats().await.creates, 2);

    // And the damage is permanent: the store points at one of them, so the
    // other is an orphan no later pass will ever touch or clean up.
    let link =
        h.db.store
            .link_by_uid(&h.collection, uid)
            .await
            .expect("a read")
            .expect("a row exists");
    let tracked = link.notion_page_id.expect("it has a page id");
    let orphans: Vec<&str> = pages
        .iter()
        .map(|p| p.id.as_str())
        .filter(|id| *id != tracked)
        .collect();
    assert_eq!(
        orphans.len(),
        1,
        "one of the two pages is tracked and the other is not"
    );

    // Pinning the consequence too: later passes do not notice or repair it.
    h.phone
        .put(
            &h.href("race"),
            &vevent(uid, "Edited", "20260318T090000Z", "20260318T100000Z"),
        )
        .await;
    h.calendar_pass().await.expect("a later pass succeeds");
    let after = h.mock.live_pages_with_uid(&h.target, uid).await;
    assert_eq!(after.len(), 2, "still two");
    let orphan = h.mock.page(orphans[0]).await.expect("the orphan is there");
    assert_eq!(
        h.title_of(&orphan),
        "Contended",
        "the orphan keeps the stale title forever"
    );
}

/// expect:current
///
/// The damage scales with the number of replicas, which is the part worth
/// saying out loud: it is not "two replicas might occasionally duplicate an
/// event", it is one page per replica, every time, for every event that is
/// new when they overlap. Four passes, four pages, measured.
///
/// A second failure mode lives here too, reachable under a tighter
/// interleaving than this test pins. `put_link` is an upsert arbitrated on
/// `(calendar_uri, href)`, and the table also carries
/// `UNIQUE (calendar_uri, uid)`. Postgres only resolves a conflict on the
/// arbiter index; a speculative insert that hits the *other* unique index
/// while the first transaction is still open raises rather than falling into
/// the `DO UPDATE`. Observed, during the writing of this suite:
///
/// ```text
/// Storage("error returned from database: duplicate key value violates
///          unique constraint \"event_link_calendar_uri_uid_key\"")
/// ```
///
/// That one is the *survivable* failure -- the token did not move, so the
/// next tick replays -- which is more than can be said for the duplicate
/// pages. Both are the same root cause: several passes, one event, no lock.
/// So the assertion below is "concurrency costs something", with the
/// something named, rather than one interleaving pinned as the truth.
#[tokio::test]
async fn four_passes_at_once_make_four_pages() {
    let h = Harness::start().await;
    let uid = "stampede@example.test";
    h.phone
        .put(
            &h.href("stampede"),
            &vevent(uid, "Contended", "20260318T090000Z", "20260318T100000Z"),
        )
        .await;

    h.mock.set_query_delay(Duration::from_millis(200)).await;
    let (a, b, c, d) = tokio::join!(
        h.calendar_pass(),
        h.calendar_pass(),
        h.calendar_pass(),
        h.calendar_pass()
    );
    h.mock.set_query_delay(Duration::ZERO).await;

    let failures: Vec<String> = [a, b, c, d]
        .into_iter()
        .filter_map(|r| r.err().map(|e| e.to_string()))
        .collect();
    let pages = h.mock.live_pages_with_uid(&h.target, uid).await;

    assert!(
        !failures.is_empty() || pages.len() > 1,
        "four passes over one new event came out clean, which would mean the \
         create path had become safe to run concurrently -- check whether \
         `replicas: 1` is still needed before believing it"
    );
    println!(
        "four concurrent passes over one new event: {} failed, {} pages exist\n  failures: {:?}",
        failures.len(),
        pages.len(),
        failures
    );

    // Whatever happened, the next quiet pass must not make it worse.
    let before = h.mock.stats().await.creates;
    h.calendar_pass().await.expect("a lone pass succeeds");
    assert_eq!(
        h.mock.stats().await.creates,
        before,
        "a later pass created yet another page"
    );
}

// ===========================================================================
// 7. An object the bridge cannot map
// ===========================================================================

/// expect:holds
///
/// A VTODO, or an event with no DTSTART, has no row to be. Refusing the batch
/// over it would stop every other event in the collection from syncing, and
/// -- because the token does not move on a failed pass -- would stop them
/// forever rather than once.
///
/// The unmappable objects go in first so that "the rest of the batch" means
/// something: a server that reports in href order would hand them over before
/// the real event.
#[tokio::test]
async fn an_object_the_bridge_cannot_map_does_not_stop_the_batch() {
    let h = Harness::start().await;

    h.phone
        .put(&h.href("aaa-task"), &vtodo("task@example.test", "Buy milk"))
        .await;
    h.phone
        .put(
            &h.href("aab-dateless"),
            &dateless_vevent("dateless@example.test", "Someday"),
        )
        .await;
    let good = "zzz-good@example.test";
    h.phone
        .put(
            &h.href("zzz-good"),
            &vevent(good, "Real event", "20260319T090000Z", "20260319T100000Z"),
        )
        .await;

    let applied = h
        .calendar_pass()
        .await
        .expect("an unmappable object must not fail the pass");
    assert_eq!(applied, 3, "all three objects were handed to the handler");
    assert!(
        h.token().await.is_some(),
        "the pass completed, so the token moved"
    );

    assert!(
        h.page_for(good).await.is_some(),
        "the mappable event in the same batch did not reach Notion"
    );
    assert_eq!(
        h.mock.stats().await.creates,
        1,
        "exactly one page: the one object that had an event in it"
    );
    assert!(
        h.page_for("task@example.test").await.is_none(),
        "a VTODO must not become a calendar page"
    );
    assert!(
        h.page_for("dateless@example.test").await.is_none(),
        "an event with no DTSTART has nowhere to go"
    );

    // And it stays that way: the unmappable objects are not retried forever.
    h.mock.reset_stats().await;
    h.both().await.expect("the next pass is quiet");
    assert_eq!(h.mock.stats().await.writes(), 0);
}

// ===========================================================================
// Stress
// ===========================================================================

/// expect:holds
///
/// The same invariants, with enough events that an off-by-one in the paging
/// or a duplicate create has somewhere to hide. 200 is over the mock's
/// `page_size` of 100 twice over, so `changed_since` has to follow the cursor
/// to see them all.
#[tokio::test]
async fn two_hundred_events_make_two_hundred_pages_once() {
    let h = Harness::start().await;
    const N: usize = 200;

    for i in 0..N {
        let uid = format!("bulk-{i:03}@example.test");
        h.phone
            .put(
                &h.href(&format!("bulk-{i:03}")),
                &vevent(
                    &uid,
                    &format!("Event {i}"),
                    "20260320T090000Z",
                    "20260320T100000Z",
                ),
            )
            .await;
    }

    let applied = h.calendar_pass().await.expect("the batch applies");
    assert_eq!(applied, N, "every object was reported");
    let stats = h.mock.stats().await;
    assert_eq!(stats.creates, N, "one create each, no more");
    assert_eq!(stats.updates, 0, "nothing was created and then updated");

    h.notion_pass().await.expect("the pull settles");
    assert_eq!(
        h.mock.pages().await.len(),
        N,
        "exactly {N} pages, so the pull did not add any"
    );

    // Paging: 200 rows at page_size 100 is three requests, the third empty of
    // new rows. Whatever the exact number, the pull must have followed a
    // cursor at all.
    h.mock.reset_stats().await;
    h.notion_pass().await.expect("an idle pull");
    assert!(
        h.mock.stats().await.queries >= 1,
        "the pull asked at least once"
    );

    // And then quiet.
    h.mock.reset_stats().await;
    let puts = h
        .calendar
        .counts
        .puts
        .load(std::sync::atomic::Ordering::SeqCst);
    for _ in 0..3 {
        h.both().await.expect("idle passes");
    }
    assert_eq!(h.mock.stats().await.writes(), 0, "{N} events, still idle");
    assert_eq!(
        h.calendar
            .counts
            .puts
            .load(std::sync::atomic::Ordering::SeqCst),
        puts,
        "{N} events, still no calendar writes"
    );
}

// ===========================================================================
// What the suite found on the way past
// ===========================================================================

/// expect:current
///
/// The guard that is supposed to make the Notion direction self-suppressing
/// cannot fire. Both `push_to_calendar` and `apply_notion_page` compare the
/// rewritten object against the one the calendar already holds and decline to
/// write when they are the same -- and the README states that as the reason
/// no bookkeeping is needed:
///
/// > The guard needs no bookkeeping: if rewriting produces text the calendar
/// > already holds, nothing is written, so no new ETag is minted and there is
/// > nothing to echo.
///
/// `apply_fields_to_ics` rewrites `DTSTAMP` to `Utc::now()` on every call, so
/// the two strings are never equal, and the comparison is dead code. What
/// actually stops the loop is the `notion_edited` column -- bookkeeping, and
/// the only thing standing between this bridge and the round trip it was
/// written to avoid.
///
/// The visible cost is one spurious calendar PUT for every page the Notion
/// direction looks at for the first time, each one minting an ETag the
/// calendar direction then has to recognise and discard. It converges; it
/// just converges one write later than the design says, through a different
/// mechanism than the design says.
///
/// `tests/bridge.rs::an_edit_that_changes_nothing_is_not_written_back`
/// asserts the opposite, and passes -- because `DTSTAMP` has one-second
/// resolution and both of its passes land inside the same second. The second
/// half of this test is the same scenario with 1.1 seconds between the
/// passes, which is still three hundred times tighter than the thirty-second
/// poll the bridge actually runs on.
#[tokio::test]
async fn the_first_pull_rewrites_an_event_nothing_changed_about() {
    let h = Harness::start().await;
    let uid = "dtstamp@example.test";
    let href = h.href("dtstamp");
    let original = vevent(uid, "Unchanged", "20260322T090000Z", "20260322T100000Z");
    h.phone.put(&href, &original).await;

    h.calendar_pass().await.expect("the event becomes a page");
    assert_eq!(
        h.calendar
            .counts
            .puts
            .load(std::sync::atomic::Ordering::SeqCst),
        0,
        "the calendar direction does not write to the calendar"
    );
    let page = h.page_for(uid).await.expect("a page exists");

    // Nothing has happened in Notion. The page was made from this very
    // object, seconds ago.
    h.notion_pass().await.expect("the first pull");
    assert_eq!(
        h.calendar
            .counts
            .puts
            .load(std::sync::atomic::Ordering::SeqCst),
        1,
        "if this is now 0 the guard has started working -- rewrite this test \
         as the guarantee it was meant to be"
    );

    let stored = h.phone.get(&href).await.expect("the object is there");
    let strip = |s: &str| {
        s.lines()
            .filter(|l| !l.starts_with("DTSTAMP:"))
            .collect::<Vec<_>>()
            .join("\n")
    };
    assert_eq!(
        strip(&stored),
        strip(&original),
        "nothing but DTSTAMP moved, and DTSTAMP is the whole reason it was written"
    );
    assert_ne!(
        stored, original,
        "the rewrite is not the identity, which is the finding"
    );

    // Now the scenario the unit test claims is safe: Notion was touched, and
    // nothing in it moved. The title is set to what it already was.
    //
    // Across a DTSTAMP second boundary, so that "nothing moved" is not
    // accidentally true of the text as well. A production poll is thirty
    // seconds; this is 1.1.
    tokio::time::sleep(Duration::from_millis(1100)).await;
    let touched =
        harness::at(&h.watermark().await.expect("a watermark")) + chrono::Duration::seconds(1);
    h.mock.edit_title(&page.id, "Unchanged", touched).await;

    h.notion_pass().await.expect("the second pull");
    assert_eq!(
        h.calendar
            .counts
            .puts
            .load(std::sync::atomic::Ordering::SeqCst),
        2,
        "an edit that changed nothing was not written back -- which is what \
         tests/bridge.rs asserts, and what this one finds to be false once the \
         two passes are more than a second apart"
    );
    let rewritten = h.phone.get(&href).await.expect("still there");
    assert_eq!(
        strip(&rewritten),
        strip(&stored),
        "and again, DTSTAMP is the only thing that moved"
    );

    // It does settle, though -- through `notion_edited`, not through the
    // content comparison.
    let puts = h
        .calendar
        .counts
        .puts
        .load(std::sync::atomic::Ordering::SeqCst);
    for _ in 0..4 {
        h.both().await.expect("idle passes");
    }
    assert_eq!(
        h.calendar
            .counts
            .puts
            .load(std::sync::atomic::Ordering::SeqCst),
        puts,
        "one spurious write, not a loop"
    );
}

/// expect:current
///
/// A row typed into the database by hand -- a page that started life in
/// Notion rather than on the calendar -- never reaches the calendar at all.
/// It has no `CalDAV UID`, so `fields.uid` is empty, and
/// `apply_fields_to_ics` returns `None` for an empty UID. The bridge logs
/// "cannot rewrite this object" at WARN and moves on, every pass, forever.
///
/// `mapping::uid_for_page` exists for precisely this case and is called from
/// nowhere: `grep -rn uid_for_page src/` finds only its definition. The piece
/// that would mint a UID for a Notion-born page was written and never wired
/// in.
///
/// Pinned as current behaviour. It is one-directional sync for anything that
/// did not start on the calendar, and nothing in the 101 unit tests says so
/// because the Notion fakes in them always hand back a UID.
#[tokio::test]
async fn a_page_authored_in_notion_never_reaches_the_calendar() {
    let h = Harness::start().await;
    let page = h
        .mock
        .author_page(
            &h.target,
            "Typed straight into Notion",
            harness::at("2026-03-21T09:00:00Z"),
            Utc::now(),
        )
        .await;

    h.notion_pass().await.expect("the pass does not fail");

    assert_eq!(
        h.calendar
            .counts
            .puts
            .load(std::sync::atomic::Ordering::SeqCst),
        0,
        "if this now writes, the gap has been closed -- turn this test round"
    );
    let batch = h
        .calendar
        .sync(&h.collection, None)
        .await
        .expect("the collection is readable");
    assert!(
        batch.changes.is_empty(),
        "the calendar should still be empty; it holds {:?}",
        batch.changes.iter().map(|c| &c.href).collect::<Vec<_>>()
    );
    assert!(
        h.db.store
            .link_by_uid(&h.collection, "")
            .await
            .expect("a read")
            .is_none(),
        "no link row was made for it either"
    );
    assert!(
        h.mock.page(&page).await.is_some(),
        "the page is still sitting in Notion, unreferenced"
    );
}
