//! What the bridge did, and how far behind it is.
//!
//! A background worker has no request to time and no status code to count, so
//! the usual service metrics say nothing about it. Everything here answers a
//! question that was previously only answerable by reading the log, or not at
//! all:
//!
//! - `bridge.echoes.suppressed` is the one to watch, and it is the reason
//!   this module exists. The two echo guards -- the stored ETag on the way
//!   out, and the byte-identical rewrite on the way back -- are the only
//!   things stopping a change going round the loop forever: calendar edit to
//!   Notion, Notion edit back to calendar, calendar edit to Notion. When they
//!   work they are silent, which is precisely the problem. Read against
//!   `bridge.calendar.writes`, this is the test: writes climbing while
//!   suppressions stay flat and `bridge.changes.applied` shows nothing new
//!   means the loop-breaker has stopped breaking the loop.
//!
//! - `bridge.watermark.age` is "how far behind are we", in seconds, and it is
//!   the one number a person actually wants. The Notion direction has a real
//!   answer: its cursor *is* a timestamp, so the age is the clock minus the
//!   cursor. The calendar direction's sync token is an opaque counter with no
//!   time in it, so there is no honest age to report for it, and reporting a
//!   made-up one would be worse than reporting none.
//!
//! - `bridge.pass.age` is what the calendar direction gets instead: seconds
//!   since that direction last completed a pass. It answers the failure that
//!   actually happens -- the loop wedged or erroring every tick -- which the
//!   token cannot speak to anyway.
//!
//! - `bridge.notion.requests` exists because Notion's rate limit is roughly
//!   three requests a second and the pull loop pages through results without
//!   anything counting the pages.
//!
//! Nothing here records an event's summary, description, location or
//! attendees, and nothing records a Notion page's content. Those are personal
//! data and a metric label is forever. Counts and bounded enumerations only;
//! the one identifier-shaped label is `operation`, which comes from a fixed
//! list in this file.
//!
//! Instruments are built once behind a `OnceLock` over `global::meter`. With
//! no meter provider installed -- which is what no `OTEL_EXPORTER_OTLP_ENDPOINT`
//! leaves behind -- `global::meter` returns a no-op meter and every call here
//! becomes a cheap nothing. The tests exercise these paths with no provider
//! at all and that is the same code path production takes before
//! `telemetry::init` has run.
//!
//! Querying note, shared with the other services in this cluster:
//! OpenTelemetry maps the resource's `service.name` onto Prometheus's `job`
//! label. Filter with `job="notion-bridge"`, not `service_name=`.

use opentelemetry::metrics::{Counter, Histogram};
use opentelemetry::{global, KeyValue};
use std::collections::HashMap;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::OnceLock;

/// The two directions, spelled once.
///
/// `&'static str` and not a `String` anywhere: these are metric labels and a
/// span attribute, and a direction is one of exactly two things forever.
pub const CALENDAR_TO_NOTION: &str = "calendar_to_notion";
pub const NOTION_TO_CALENDAR: &str = "notion_to_calendar";

/// Unix seconds of the Notion watermark, and of the last completed pass in
/// each direction. Zero means "never", which the callbacks treat as "nothing
/// to say" rather than as an age of fifty-six years.
///
/// Plain atomics read by observable gauges rather than UpDownCounters: an
/// age is a value at an instant, not a sum of deltas, and the one time this
/// family of instrument was built the other way round in this cluster it
/// exported zero under load and cost a long investigation to explain.
static LAST_PASS_CAL: AtomicI64 = AtomicI64::new(0);
static LAST_PASS_NOTION: AtomicI64 = AtomicI64::new(0);

/// The Notion watermark, per calendar.
///
/// A single atomic until links became plural, which would have made this
/// gauge meaningless the moment a second one existed: each link's pass would
/// overwrite the other's value and the series would flap between two
/// unrelated numbers at the collection interval. That is the same shape as
/// the `service.instance.id` collision that made notion-caldav-saas's
/// counters run backwards -- one series being written by two reporters.
static WATERMARKS: std::sync::OnceLock<std::sync::RwLock<HashMap<String, i64>>> =
    std::sync::OnceLock::new();

fn watermarks() -> &'static std::sync::RwLock<HashMap<String, i64>> {
    WATERMARKS.get_or_init(|| std::sync::RwLock::new(HashMap::new()))
}

pub struct Instruments {
    pass_duration: Histogram<f64>,
    changes_applied: Counter<u64>,
    notion_requests: Counter<u64>,
    notion_duration: Histogram<f64>,
    calendar_reads: Counter<u64>,
    calendar_writes: Counter<u64>,
    echoes_suppressed: Counter<u64>,
}

static INSTRUMENTS: OnceLock<Instruments> = OnceLock::new();

/// Explicit, and in seconds.
///
/// The OTel defaults are `[0, 5, 10, 25, 50, 75, 100, 250, ...]` and are
/// meant for milliseconds; recording seconds against them puts every real
/// observation in the first bucket and makes `histogram_quantile` return a
/// constant. That mistake already produced a quarter of meaningless
/// load-test numbers on notion-caldav-saas.
const SECONDS: &[f64] = &[
    0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0, 60.0, 120.0,
];

fn instruments() -> &'static Instruments {
    INSTRUMENTS.get_or_init(|| {
        let meter = global::meter("notion-bridge");

        // Observed, not pushed: an age has to be computed at collection time
        // or it is the age of the last thing that happened to call a
        // recording function, which for an idle bridge is never.
        let _ = meter
            .f64_observable_gauge("bridge.watermark.age")
            .with_unit("s")
            .with_description(
                "How far behind Notion's own last-edited clock the bridge's cursor is. Reported \
                 for the Notion direction only -- the calendar's sync token is an opaque counter \
                 with no time in it, and inventing one would be worse than reporting none.",
            )
            .with_callback(|observer| {
                let Ok(marks) = watermarks().read() else {
                    return;
                };
                // One point per calendar. Without the label the points would
                // be the same series reported repeatedly, and whichever
                // arrived last would win.
                for (calendar, at) in marks.iter() {
                    if let Some(age) = age_since(*at) {
                        observer.observe(
                            age,
                            &[
                                KeyValue::new("direction", NOTION_TO_CALENDAR),
                                KeyValue::new("calendar", calendar.clone()),
                            ],
                        );
                    }
                }
            })
            .build();

        let _ = meter
            .f64_observable_gauge("bridge.pass.age")
            .with_unit("s")
            .with_description(
                "Seconds since this direction last completed a pass. Rises without bound when a \
                 loop wedges or fails every tick, which is the failure the sync token cannot \
                 speak to.",
            )
            .with_callback(|observer| {
                if let Some(age) = age_of(&LAST_PASS_CAL) {
                    observer.observe(age, &[KeyValue::new("direction", CALENDAR_TO_NOTION)]);
                }
                if let Some(age) = age_of(&LAST_PASS_NOTION) {
                    observer.observe(age, &[KeyValue::new("direction", NOTION_TO_CALENDAR)]);
                }
            })
            .build();

        Instruments {
            pass_duration: meter
                .f64_histogram("bridge.pass.duration")
                .with_unit("s")
                .with_description("Duration of one sync pass, by direction and outcome")
                .with_boundaries(SECONDS.to_vec())
                .build(),
            changes_applied: meter
                .u64_counter("bridge.changes.applied")
                .with_description("Changes carried across in a pass, by direction")
                .build(),
            notion_requests: meter
                .u64_counter("bridge.notion.requests")
                .with_description(
                    "HTTP requests made to the Notion API, by operation and outcome. The limit is \
                     about three a second and the pull loop pages, so the count is not the number \
                     of changes.",
                )
                .build(),
            notion_duration: meter
                .f64_histogram("bridge.notion.request.duration")
                .with_unit("s")
                .with_description("Latency of one Notion API call")
                .with_boundaries(SECONDS.to_vec())
                .build(),
            calendar_reads: meter
                .u64_counter("bridge.calendar.reads")
                .with_description("CalDAV reads, by operation (sync report, GET) and outcome")
                .build(),
            calendar_writes: meter
                .u64_counter("bridge.calendar.writes")
                .with_description(
                    "CalDAV writes, by operation (PUT, DELETE) and outcome. Read against \
                     echoes.suppressed: writes climbing while suppressions stay flat is a loop.",
                )
                .build(),
            echoes_suppressed: meter
                .u64_counter("bridge.echoes.suppressed")
                .with_description(
                    "Changes recognised as this bridge's own echo and not acted on. The \
                     loop-breaker working, counted -- it is otherwise entirely silent.",
                )
                .build(),
        }
    })
}

/// Seconds between a stored unix timestamp and now, or `None` if nothing has
/// been stored yet. A negative age -- Notion's clock ahead of this one --
/// is clamped to zero rather than exported, because a negative duration on a
/// gauge reads as a bug in the bridge rather than as clock skew.
fn age_of(cell: &AtomicI64) -> Option<f64> {
    age_since(cell.load(Ordering::Relaxed))
}

/// Zero means "never", which reads as "nothing to say" rather than as an age
/// of fifty-six years.
fn age_since(at: i64) -> Option<f64> {
    if at == 0 {
        return None;
    }
    let now = chrono::Utc::now().timestamp();
    Some(((now - at) as f64).max(0.0))
}

/// Force the observable gauges to exist before anything has happened.
///
/// Without this the callbacks are registered the first time some *other*
/// metric is recorded, so a bridge that has not yet completed a pass -- which
/// is exactly when "how far behind is it" is worth asking -- has no gauge at
/// all. Called once from `main`.
pub fn init() {
    let _ = instruments();
}

/// Classify a response for the `outcome` label without letting every distinct
/// status code become its own series.
pub fn status_class(status: u16) -> &'static str {
    match status {
        200..=299 => "2xx",
        401 => "401",
        403 => "403",
        404 => "404",
        409 => "409",
        412 => "412",
        429 => "429",
        400..=499 => "4xx",
        500..=599 => "5xx",
        _ => "other",
    }
}

/// One finished pass of one direction.
pub fn pass(direction: &'static str, seconds: f64, applied: u64, ok: bool) {
    let labels = [
        KeyValue::new("direction", direction),
        KeyValue::new("outcome", if ok { "ok" } else { "error" }),
    ];
    instruments().pass_duration.record(seconds, &labels);
    if applied > 0 {
        instruments()
            .changes_applied
            .add(applied, &[KeyValue::new("direction", direction)]);
    }
    if ok {
        let now = chrono::Utc::now().timestamp();
        match direction {
            NOTION_TO_CALENDAR => LAST_PASS_NOTION.store(now, Ordering::Relaxed),
            _ => LAST_PASS_CAL.store(now, Ordering::Relaxed),
        }
    }
}

/// The Notion cursor, as Notion's own `last_edited_time` rather than this
/// machine's clock -- which is also how it is stored, and for the same
/// reason: a watermark taken from the local clock is wrong by the skew.
pub fn notion_watermark(calendar_uri: &str, at: chrono::DateTime<chrono::Utc>) {
    let _ = instruments();
    if let Ok(mut marks) = watermarks().write() {
        marks.insert(calendar_uri.to_string(), at.timestamp());
    }
}

/// One Notion API call. `operation` comes from `notion::operation_of`, which
/// maps a request onto a fixed list of names -- never onto its path, which
/// carries a data source id and a page id.
pub fn notion_request(operation: &'static str, outcome: &'static str, seconds: f64) {
    let labels = [
        KeyValue::new("operation", operation),
        KeyValue::new("outcome", outcome),
    ];
    instruments().notion_requests.add(1, &labels);
    instruments().notion_duration.record(seconds, &labels);
}

/// One CalDAV read.
pub fn calendar_read(operation: &'static str, outcome: &'static str) {
    instruments().calendar_reads.add(
        1,
        &[
            KeyValue::new("operation", operation),
            KeyValue::new("outcome", outcome),
        ],
    );
}

/// One CalDAV write. Counted on the attempt rather than on success, so a
/// write that is being refused still shows up as the bridge trying.
pub fn calendar_write(operation: &'static str, outcome: &'static str) {
    instruments().calendar_writes.add(
        1,
        &[
            KeyValue::new("operation", operation),
            KeyValue::new("outcome", outcome),
        ],
    );
}

/// One change recognised as this bridge's own echo.
///
/// `reason` separates the guards, which fail differently, and keeping them
/// apart is the point: a single "echoes suppressed" number would have hidden
/// what the split immediately showed.
///
/// - `etag` is the outbound guard, reading the tag it recorded when it last
///   wrote. It works.
/// - `already_applied` is the inbound overlap-window guard, recognising a
///   page it has already seen at this `last_edited_time`. It works.
/// - `identical` is the inbound guard that is supposed to notice the
///   calendar already says exactly what Notion is asking for. Measured on
///   2026-11-26, it never fires for an existing object:
///   `mapping::apply_fields_to_ics` sets DTSTAMP to now on every rewrite, so
///   its output is never byte-identical to its input. See the note at the
///   call site in `bridge.rs`. The series sits at zero, and that zero is the
///   finding rather than a gap in the measurement.
pub fn echo_suppressed(direction: &'static str, reason: &'static str) {
    instruments().echoes_suppressed.add(
        1,
        &[
            KeyValue::new("direction", direction),
            KeyValue::new("reason", reason),
        ],
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unset_watermark_has_no_age_rather_than_an_enormous_one() {
        // Zero is "never", not 1970. Exporting the latter would have every
        // fresh pod report that it is fifty-six years behind.
        static NEVER: AtomicI64 = AtomicI64::new(0);
        assert_eq!(age_of(&NEVER), None);
    }

    #[test]
    fn a_watermark_in_the_future_reports_zero_rather_than_a_negative_age() {
        // Notion stamps the cursor, so its clock and this one can disagree.
        // A negative age reads as a bug in the bridge; it is skew.
        static AHEAD: AtomicI64 = AtomicI64::new(0);
        AHEAD.store(chrono::Utc::now().timestamp() + 600, Ordering::Relaxed);
        assert_eq!(age_of(&AHEAD), Some(0.0));
    }

    #[test]
    fn recording_without_a_meter_provider_is_a_no_op_rather_than_a_panic() {
        // The state every test and every unconfigured deployment is in:
        // `global::meter` hands back a no-op meter. If this ever started
        // panicking, the no-endpoint path would take the bridge down.
        init();
        pass(CALENDAR_TO_NOTION, 0.1, 3, true);
        notion_request("query", "2xx", 0.2);
        calendar_read("sync", "ok");
        calendar_write("put", "ok");
        echo_suppressed(NOTION_TO_CALENDAR, "identical");
        notion_watermark("/calendars/alice/work/", chrono::Utc::now());
    }
}
