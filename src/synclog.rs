//! What the bridge did, written where the portal can show it.
//!
//! One row per applied change, in both directions, so a person can follow an
//! edit across the round trip: the calendar changed, the page was written,
//! the page changed, the `.ics` was written.
//!
//! **Best-effort, and that is the design.** Every call swallows its own
//! failure and warns. A log is a record of work, not part of it -- a sync
//! that aborts because it could not describe itself is strictly worse than
//! one that ran and said nothing. The portal's database is a different
//! machine from the one being synced, and it being briefly unreachable must
//! not stop calendars from working.
//!
//! Echoes are not recorded. The guards fire on every change the bridge
//! itself wrote, and logging them would bury the four real entries under
//! four more that mean "nothing happened".

use sqlx::PgPool;

pub const CALENDAR_TO_NOTION: &str = "calendar_to_notion";
pub const NOTION_TO_CALENDAR: &str = "notion_to_calendar";

/// What happened to the far side.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Created,
    Updated,
    Deleted,
    Failed,
}

impl Action {
    fn as_str(self) -> &'static str {
        match self {
            Action::Created => "created",
            Action::Updated => "updated",
            Action::Deleted => "deleted",
            Action::Failed => "failed",
        }
    }
}

/// One entry. `None` on every optional field, because each direction knows
/// different things: a deletion arriving from the calendar has no summary
/// left to report, and a page created from an `.ics` has no page id until
/// Notion answers.
#[derive(Debug, Clone, Default)]
pub struct Entry<'a> {
    pub summary: Option<&'a str>,
    pub uid: Option<&'a str>,
    pub notion_page_id: Option<&'a str>,
    pub detail: Option<String>,
}

/// Records one applied change. Never returns an error; see the module note.
pub async fn record(
    pool: Option<&PgPool>,
    calendar_uri: &str,
    direction: &str,
    action: Action,
    entry: Entry<'_>,
) {
    let Some(pool) = pool else {
        return;
    };
    let result = sqlx::query(
        "INSERT INTO sync_event
           (calendar_uri, direction, action, summary, uid, notion_page_id, detail)
         VALUES ($1, $2, $3, $4, $5, $6, $7)",
    )
    .bind(calendar_uri)
    .bind(direction)
    .bind(action.as_str())
    .bind(entry.summary)
    .bind(entry.uid)
    .bind(entry.notion_page_id)
    .bind(entry.detail.as_deref())
    .execute(pool)
    .await;

    if let Err(e) = result {
        // Warn, and carry on. The sync itself already succeeded by the time
        // this runs.
        tracing::warn!(error = %e, calendar = %calendar_uri, "could not record a sync event");
    }
}

/// Drops entries past the newest `keep` for this calendar.
///
/// Called after writing rather than on a timer: there is no scheduler here,
/// and the only moment the table is known to have grown is the moment
/// something was added to it.
///
/// Per calendar, not globally -- a busy calendar must not evict a quiet
/// one's history, which is exactly what `ORDER BY at DESC LIMIT n` over the
/// whole table would do.
pub async fn trim(pool: Option<&PgPool>, calendar_uri: &str, keep: i64) {
    let Some(pool) = pool else {
        return;
    };
    let result = sqlx::query(
        "DELETE FROM sync_event
          WHERE calendar_uri = $1
            AND id NOT IN (
              SELECT id FROM sync_event
               WHERE calendar_uri = $1
               ORDER BY at DESC, id DESC
               LIMIT $2
            )",
    )
    .bind(calendar_uri)
    .bind(keep)
    .execute(pool)
    .await;

    if let Err(e) = result {
        tracing::warn!(error = %e, calendar = %calendar_uri, "could not trim sync events");
    }
}

/// How many entries each calendar keeps.
///
/// Enough to cover a day of ordinary editing and a full resync, which is the
/// case somebody actually looks at the log for. Unbounded would make one
/// restart-loop fill the portal's database.
pub const KEEP_PER_CALENDAR: i64 = 200;
