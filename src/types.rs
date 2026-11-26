//! The shapes every part of the bridge agrees on.
//!
//! This file exists first and on purpose: four pieces of this program are
//! written against each other, and the expensive way to find out they
//! disagreed is at merge time.

use chrono::{DateTime, Utc};

/// One resource that changed, as `sync-collection` reports it.
///
/// The report is collapsed per resource -- an event edited five times arrives
/// once, with its final state -- so nothing here is a step in a sequence and
/// nothing has to be replayed in order.
#[derive(Debug, Clone, PartialEq)]
pub struct Change {
    /// Full path, e.g. `/calendars/huy/work/abc.ics`.
    pub href: String,
    pub kind: ChangeKind,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ChangeKind {
    /// Present, with its current body and tag. Covers both "new" and
    /// "modified": the bridge cannot tell them apart from a sync report and
    /// does not need to.
    Present { ics: String, etag: String },
    /// Gone. The server keeps reporting this until the token moves past it.
    Gone,
}

/// A batch, and the token to store *after* the batch has been applied.
#[derive(Debug, Clone)]
pub struct SyncBatch {
    pub changes: Vec<Change>,
    pub next_token: String,
}

/// The part of an event Notion can hold.
///
/// Deliberately small. Everything else -- RRULE, VALARM, TRANSP, X- properties
/// -- stays in the iCalendar on the CalDAV side, which is the only place that
/// keeps it. Projecting it into Notion and back would lose it silently.
#[derive(Debug, Clone, PartialEq)]
pub struct EventFields {
    pub uid: String,
    pub summary: String,
    pub description: String,
    pub location: String,
    pub start: DateTime<Utc>,
    pub end: Option<DateTime<Utc>>,
    pub all_day: bool,
}

/// What the bridge remembers about one event.
#[derive(Debug, Clone, PartialEq)]
pub struct Link {
    pub calendar_uri: String,
    /// The resource path, which is what a sync report names. The key is this
    /// rather than the UID because a *deleted* resource arrives as an href
    /// and nothing else -- its body, and the UID inside it, are already gone.
    /// Keying on the UID would leave the bridge unable to say which Notion
    /// page a deletion referred to.
    pub href: String,
    pub uid: String,
    pub notion_page_id: Option<String>,
    pub state: LinkState,
    /// The ETag the bridge itself last wrote. A change arriving with this tag
    /// is the bridge hearing its own echo, not a user edit.
    pub etag_we_wrote: Option<String>,
    pub notion_edited: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkState {
    /// A page is being created. The row is written *before* the Notion call,
    /// so a crash leaves a trace to recover from instead of an orphan.
    Creating,
    Linked,
    /// Archived in Notion. Kept rather than deleted, so a later change for
    /// the same UID is recognised as a revival.
    Archived,
}

/// Where the Notion side lives. Every field is an id, never a name: a
/// property id survives the user renaming the column, which is the closest
/// thing Notion offers to a schema that cannot be broken.
#[derive(Debug, Clone, PartialEq)]
pub struct NotionTarget {
    pub data_source_id: String,
    pub prop_title: String,
    pub prop_date: String,
    pub prop_notes: String,
    pub prop_location: String,
    pub prop_uid: String,
}
