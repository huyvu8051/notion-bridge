//! The three seams, as traits.
//!
//! Each is implemented once against the real thing and once as a fake in
//! tests. The point is not abstraction for its own sake: the echo-suppression
//! and conflict rules are the parts most likely to be wrong, and they are
//! only testable at all if Notion and the calendar can be faked.

use crate::types::*;
use async_trait::async_trait;

pub type Result<T> = std::result::Result<T, Error>;

/// Which side of a link refused a credential.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Provider {
    Notion,
    Google,
}

impl std::fmt::Display for Provider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Provider::Notion => "notion",
            Provider::Google => "google",
        })
    }
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// The stored sync token is no longer one the server recognises. RFC 6578
    /// says refuse rather than resync, and caldav-rs does: the caller must
    /// start again from nothing. Treating this as a transient failure is how
    /// a bridge gets stuck forever after a collection is recreated.
    #[error("sync token rejected; a full resync is required")]
    SyncTokenInvalid,
    /// A grant was refused: revoked in Notion's Connections settings, or
    /// revoked in the Google account's permissions, or the integration
    /// removed.
    ///
    /// Its own variant because it is the one failure with a user-facing
    /// repair and no amount of retrying fixes it -- everything else here is
    /// either transient or a bug. Folded into `Protocol`, it was
    /// indistinguishable from a malformed response, and the sync loop
    /// retried a dead grant every thirty seconds forever while the person
    /// whose calendar had stopped was told nothing.
    ///
    /// It names the provider because a link has two grants behind it and the
    /// repair differs. Without this the bridge could only know that
    /// *something* was refused, and marking the wrong row would tell someone
    /// their Notion connection was dead while the one that actually failed
    /// kept being retried.
    #[error("{0} refused the token: {1}")]
    Unauthorized(Provider, String),
    /// The collection is not there. Its own variant because it is the one
    /// failure that is routinely *expected*: unlinking removes the calendar,
    /// and the sync task for it keeps running until the supervisor's next
    /// re-read notices the link is gone. Folded into `Protocol` it logged at
    /// ERROR, so a person pressing Disconnect produced a burst of errors
    /// describing the thing they had just asked for.
    ///
    /// Not a reason to stop: the supervisor restarts a task that returns, so
    /// stopping here would be respawned a minute later and fail the same way
    /// with the same noise.
    #[error("the collection is gone")]
    CollectionGone,
    /// The provider refused *this change* and will refuse it again.
    ///
    /// A validation error, not a fault: an event whose end is before its
    /// start, a field the provider will not accept. Its own variant for the
    /// same reason `Unauthorized` has one -- retrying never fixes it -- but
    /// with the opposite consequence. `Unauthorized` stops the link;
    /// this one must not stop anything, because the change that cannot
    /// apply is one change and everything behind it in the batch is fine.
    ///
    /// Without this, a single malformed event took the whole collection
    /// down: the pass failed on it, the sync token never advanced, the
    /// batch arrived again thirty seconds later, and it failed on the same
    /// event forever. One bad row, one calendar stopped, and nothing in the
    /// product said which row.
    ///
    /// It carries the event so the skip can be recorded against something a
    /// person recognises. A skip nobody can see is the thing `sync_once`'s
    /// own comment warns about -- "how a bridge loses an event and never
    /// notices" -- and the answer to that warning is not to refuse to skip,
    /// it is to make the skip visible.
    #[error("rejected: {0}")]
    Rejected(String),
    #[error("transport: {0}")]
    Transport(String),
    #[error("unexpected response: {0}")]
    Protocol(String),
    #[error("storage: {0}")]
    Storage(String),
}

#[async_trait]
pub trait Calendar: Send + Sync {
    /// `None` token means "I have nothing": the whole collection comes back.
    async fn sync(&self, collection: &str, token: Option<&str>) -> Result<SyncBatch>;
    /// The object as it stands, with its tag. Rewriting an event means
    /// editing the text the calendar already holds -- rebuilding it from the
    /// handful of fields Notion keeps would drop the recurrence rule, the
    /// alarms and every X- property the writing client put there.
    async fn get(&self, href: &str) -> Result<Option<(String, String)>>;
    /// Writes an object. `if_match` carries the tag the caller believes is
    /// current; `None` means "create only if absent".
    async fn put(&self, href: &str, ics: &str, if_match: Option<&str>) -> Result<String>;
    async fn delete(&self, href: &str, if_match: Option<&str>) -> Result<()>;
}

#[async_trait]
pub trait Notion: Send + Sync {
    /// Creates the database from the template if it is missing, and puts back
    /// any property that has been deleted since. Returns the ids to use.
    /// Resolves the Notion side.
    ///
    /// `database_id` names a database that already exists -- the one Notion
    /// duplicated into the workspace during consent -- and when it is given,
    /// nothing is created and nothing is searched for by title. Searching by
    /// title is the step that could pick the wrong database once a workspace
    /// holds two of them, which it does the moment somebody links a second
    /// calendar.
    async fn ensure_target(
        &self,
        parent_page_id: &str,
        database_id: Option<&str>,
    ) -> Result<NotionTarget>;
    /// The page carrying this UID, if Notion already has one. This is the
    /// only way to make creation idempotent: the API has no request key, so
    /// the UID stored on the page becomes one.
    async fn find_by_uid(&self, target: &NotionTarget, uid: &str) -> Result<Option<String>>;
    async fn create_page(&self, target: &NotionTarget, fields: &EventFields) -> Result<String>;
    async fn update_page(
        &self,
        target: &NotionTarget,
        page_id: &str,
        fields: &EventFields,
    ) -> Result<()>;
    async fn archive_page(&self, page_id: &str) -> Result<()>;
    /// Pages edited after `since`, for the Notion-to-calendar direction.
    async fn changed_since(
        &self,
        target: &NotionTarget,
        since: Option<chrono::DateTime<chrono::Utc>>,
    ) -> Result<Vec<(String, EventFields, chrono::DateTime<chrono::Utc>)>>;
}

#[async_trait]
pub trait Store: Send + Sync {
    async fn token(&self, collection: &str) -> Result<Option<String>>;
    /// Written only after every change in the batch has been applied. A
    /// token saved early is a change lost on the next crash.
    async fn set_token(&self, collection: &str, token: &str) -> Result<()>;
    /// What a calendar change names.
    async fn link_by_href(&self, calendar_uri: &str, href: &str) -> Result<Option<Link>>;
    /// What a Notion page names. The reverse direction holds a UID and no
    /// href, so it needs the other way round.
    async fn link_by_uid(&self, calendar_uri: &str, uid: &str) -> Result<Option<Link>>;
    async fn put_link(&self, link: &Link) -> Result<()>;
    /// The Notion database this calendar is bound to.
    ///
    /// Keyed by calendar, not global. It used to be a singleton table, which
    /// said in SQL that exactly one Notion database could exist.
    async fn target(&self, calendar_uri: &str) -> Result<Option<NotionTarget>>;
    async fn set_target(&self, calendar_uri: &str, target: &NotionTarget) -> Result<()>;
}
