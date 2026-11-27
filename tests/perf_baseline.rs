//! Performance baseline for the bridge: pass duration per direction, and
//! Notion calls per pass.
//!
//! Written for the 2026-11-27 baseline task and kept because the numbers are
//! only worth anything if the next person can reproduce them the same way.
//! The house rule in CLAUDE.md is not to benchmark unless something is slow;
//! this file exists because a baseline was asked for explicitly, and it is
//! `#[ignore]`d so a normal `cargo test` run does not pay for it.
//!
//! Run:
//!   cargo test --release --test perf_baseline -- --ignored --nocapture
//!
//! Both ends are the real ones the invariant suite uses: a `caldav-rs`
//! process on a socket with its own Postgres database, and `mock_notion` on
//! another socket. Nothing here touches a real Notion workspace -- the
//! `NotionClient` is pointed at the mock's base URL by `Harness::start`, and
//! there is no code path in this file that could reach api.notion.com.

mod common;
mod harness;

use std::time::Instant;

use harness::{vevent, Harness};

/// How many events the corpus holds. Large enough that per-event cost is
/// readable over the fixed cost of a pass, small enough that the whole file
/// runs in under a couple of minutes.
const N: usize = 200;

fn ms(d: std::time::Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}

fn start_of(i: usize) -> String {
    // Spread across March 2026 so the events are not all in one day.
    let day = 1 + (i % 28);
    format!("202603{day:02}T090000Z")
}

fn end_of(i: usize) -> String {
    let day = 1 + (i % 28);
    format!("202603{day:02}T093000Z")
}

#[tokio::test]
#[ignore = "baseline measurement, not a correctness check"]
async fn baseline() {
    let h = Harness::start().await;

    println!("\n=== notion-bridge performance baseline ===");
    println!("corpus: {N} events, mock Notion, real caldav-rs + Postgres\n");

    // ---------------------------------------------------------------- seed
    let seed = Instant::now();
    for i in 0..N {
        h.phone
            .put(
                &h.href(&format!("perf-{i}")),
                &vevent(
                    &format!("perf-{i}@example.test"),
                    &format!("Event {i}"),
                    &start_of(i),
                    &end_of(i),
                ),
            )
            .await;
    }
    println!(
        "seeded {N} events into the calendar in {:.0}ms ({:.2}ms/event)",
        ms(seed.elapsed()),
        ms(seed.elapsed()) / N as f64
    );

    // ------------------------------------------- calendar -> notion, cold
    h.mock.reset_stats().await;
    let t = Instant::now();
    let applied = h
        .calendar_pass()
        .await
        .expect("the first calendar pass applies the corpus");
    let cold_cal = t.elapsed();
    let cold_cal_stats = h.mock.stats().await;

    println!(
        "\ncalendar -> notion  (cold, {applied} changes)\n  \
         duration        : {:.0}ms  ({:.2}ms/event)\n  \
         notion requests : {}  ({:.2}/event)\n  \
         of which creates: {}, updates: {}, queries: {}, schema: {}",
        ms(cold_cal),
        ms(cold_cal) / applied.max(1) as f64,
        cold_cal_stats.requests,
        cold_cal_stats.requests as f64 / applied.max(1) as f64,
        cold_cal_stats.creates,
        cold_cal_stats.updates,
        cold_cal_stats.queries,
        cold_cal_stats.schema_writes,
    );

    // ------------------------------------------- notion -> calendar, cold
    h.mock.reset_stats().await;
    let cal_before = h.calendar.counts.snapshot();
    let t = Instant::now();
    h.notion_pass()
        .await
        .expect("the first notion pass settles the corpus");
    let cold_notion = t.elapsed();
    let cold_notion_stats = h.mock.stats().await;
    let cal_after = h.calendar.counts.snapshot();
    let cal_delta = (
        cal_after.0 - cal_before.0,
        cal_after.1 - cal_before.1,
        cal_after.2 - cal_before.2,
        cal_after.3 - cal_before.3,
    );

    println!(
        "\nnotion -> calendar  (cold, first pull over the same {N})\n  \
         duration        : {:.0}ms  ({:.2}ms/event)\n  \
         notion requests : {}  ({:.2}/event)\n  \
         of which creates: {}, updates: {}, queries: {}, schema: {}\n  \
         CALDAV ops      : syncs={}, gets={}, puts={}, deletes={}",
        ms(cold_notion),
        ms(cold_notion) / N as f64,
        cold_notion_stats.requests,
        cold_notion_stats.requests as f64 / N as f64,
        cold_notion_stats.creates,
        cold_notion_stats.updates,
        cold_notion_stats.queries,
        cold_notion_stats.schema_writes,
        cal_delta.0,
        cal_delta.1,
        cal_delta.2,
        cal_delta.3,
    );

    // ------------------------------------------------- steady state, idle
    // What the running process actually spends its day doing: a pass with
    // nothing to carry. This is the number that multiplies by the poll rate.
    let mut idle_cal = Vec::new();
    let mut idle_notion = Vec::new();
    let mut idle_cal_reqs = Vec::new();
    let mut idle_notion_reqs = Vec::new();

    let idle_cal_before = h.calendar.counts.snapshot();
    for _ in 0..5 {
        h.mock.reset_stats().await;
        let t = Instant::now();
        h.calendar_pass().await.expect("an idle calendar pass");
        idle_cal.push(ms(t.elapsed()));
        idle_cal_reqs.push(h.mock.stats().await.requests);

        h.mock.reset_stats().await;
        let t = Instant::now();
        h.notion_pass().await.expect("an idle notion pass");
        idle_notion.push(ms(t.elapsed()));
        idle_notion_reqs.push(h.mock.stats().await.requests);
    }
    let idle_cal_after = h.calendar.counts.snapshot();
    println!(
        "\nCalDAV ops across those 10 idle passes: syncs={}, gets={}, puts={}, deletes={}",
        idle_cal_after.0 - idle_cal_before.0,
        idle_cal_after.1 - idle_cal_before.1,
        idle_cal_after.2 - idle_cal_before.2,
        idle_cal_after.3 - idle_cal_before.3,
    );

    let med = |v: &mut Vec<f64>| {
        v.sort_by(|a, b| a.partial_cmp(b).unwrap());
        v[v.len() / 2]
    };

    println!(
        "\nsteady state (5 passes each way, nothing changed)\n  \
         calendar -> notion : {:.1}ms median, notion requests per pass {:?}\n  \
         notion -> calendar : {:.1}ms median, notion requests per pass {:?}",
        med(&mut idle_cal.clone()),
        idle_cal_reqs,
        med(&mut idle_notion.clone()),
        idle_notion_reqs,
    );

    // --------------------------------------------- one change, each way
    // The latency a user feels: a single edit, carried by a pass that has
    // the rest of the corpus to walk past.
    h.phone
        .put(
            &h.href("perf-0"),
            &vevent(
                "perf-0@example.test",
                "Event 0 edited",
                &start_of(0),
                &end_of(0),
            ),
        )
        .await;
    h.mock.reset_stats().await;
    let t = Instant::now();
    let n = h.calendar_pass().await.expect("one change carried");
    let one_change = t.elapsed();
    let one_change_stats = h.mock.stats().await;
    println!(
        "\none calendar edit, corpus of {N} ({n} change)\n  \
         duration        : {:.1}ms\n  \
         notion requests : {}",
        ms(one_change),
        one_change_stats.requests,
    );

    println!("\n=== end baseline ===\n");
}
