//! `Store`, against Postgres.
//!
//! Runtime queries rather than `sqlx::query!`: the compile-time checked macros
//! need a live database at build time, which makes `cargo build` depend on a
//! running server. Not a trade worth making for a handful of queries.

use crate::ports::{Error, Result, Store};
use crate::types::{Link, LinkState, NotionTarget};
use async_trait::async_trait;
use sqlx::{PgPool, Row};

/// Arbitrary but fixed: an advisory lock is only ever compared for equality,
/// and a value nobody else in this database would pick keeps it from colliding
/// with another application sharing the cluster. "NBDG" in ASCII, plus a
/// migration number.
///
/// Public so the test that proves `migrate` waits on it can name the same
/// number; a test that picked its own would pass whatever the code did.
pub const MIGRATION_LOCK: i64 = 0x4E42_4447_0000_0001;

/// Every `sqlx` failure is a storage failure as far as the ports see it. The
/// message is kept because "storage error" with nothing after it is the kind
/// of log line that costs an afternoon.
fn db(e: sqlx::Error) -> Error {
    Error::Storage(e.to_string())
}

/// `LinkState` to text, exhaustively. No `_` arm: adding a variant to
/// `LinkState` must fail to compile here rather than quietly pick a string.
fn state_to_db(state: LinkState) -> &'static str {
    match state {
        LinkState::Creating => "creating",
        LinkState::Linked => "linked",
        LinkState::Archived => "archived",
    }
}

/// Text back to `LinkState`. Anything else is an error.
///
/// Not a default, and not `Linked`: a row the bridge cannot interpret is a row
/// whose event it must not act on. Defaulting here would, on a downgrade past
/// a newly added state, turn "a page is being created" into "this is done" and
/// strand the half-made page forever.
fn state_from_db(raw: &str) -> Result<LinkState> {
    match raw {
        "creating" => Ok(LinkState::Creating),
        "linked" => Ok(LinkState::Linked),
        "archived" => Ok(LinkState::Archived),
        other => Err(Error::Storage(format!(
            "event_link.state holds {other:?}, which is not a LinkState"
        ))),
    }
}

#[derive(Clone)]
pub struct PgStore {
    pool: PgPool,
}

impl PgStore {
    /// Takes an already-built pool, for callers that need to configure one
    /// (tests pin a `search_path` this way). Does *not* migrate; use
    /// [`PgStore::connect`] or call [`PgStore::migrate`] yourself.
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    /// Connects and migrates, in that order, and fails if either fails.
    ///
    /// The two are deliberately not separable at this entry point: a process
    /// that starts with an un-migrated database is a process that will fail on
    /// its first real query instead, somewhere less obvious.
    pub async fn connect(url: &str) -> Result<Self> {
        let pool = PgPool::connect(url).await.map_err(db)?;
        let store = Self::new(pool);
        store.migrate().await?;
        Ok(store)
    }

    /// Runs `migrations/0001_init.sql`.
    ///
    /// Returns an error rather than logging one. Swallowing this is how a
    /// process ends up serving requests against tables that are not there.
    pub async fn migrate(&self) -> Result<()> {
        // Concatenated rather than run as separate transactions: they are
        // one unit of "bring this database up to date", and a crash between
        // two of them would leave a shape no code expects.
        let sql = concat!(
            include_str!("../migrations/0001_init.sql"),
            "\n",
            include_str!("../migrations/0002_per_link.sql"),
        );
        let mut tx = self.pool.begin().await.map_err(db)?;
        // Both replicas run this at startup, and `CREATE TABLE IF NOT EXISTS`
        // does not make the loser wait -- Postgres resolves that race by
        // failing one of them on a duplicate pg_type entry. The lock is held
        // for the transaction and released when it ends, including on error.
        sqlx::query("SELECT pg_advisory_xact_lock($1)")
            .bind(MIGRATION_LOCK)
            .execute(&mut *tx)
            .await
            .map_err(db)?;
        // Splitting the file on blank lines is fragile; run it as one batch.
        // Postgres accepts multiple statements per Execute when unprepared.
        sqlx::raw_sql(sql).execute(&mut *tx).await.map_err(db)?;
        tx.commit().await.map_err(db)?;
        Ok(())
    }

    /// Gives the one pre-existing `notion_target` row a calendar.
    ///
    /// Before migration 0002 that table held a single row keyed by `id = 1`,
    /// and which calendar it belonged to lived in `CALDAV_COLLECTION` -- an
    /// environment variable, which the migration cannot read. So the backfill
    /// happens here, once, at startup.
    ///
    /// `WHERE calendar_uri IS NULL` makes it idempotent and makes it safe
    /// with more than one link configured: only a row that has never been
    /// claimed is adopted, so this cannot steal a row that already belongs to
    /// another calendar. Returns whether it adopted anything, so the caller
    /// can say so in the log rather than leave a silent rewrite.
    pub async fn adopt_legacy_target(&self, calendar_uri: &str) -> Result<bool> {
        let done =
            sqlx::query("UPDATE notion_target SET calendar_uri = $1 WHERE calendar_uri IS NULL")
                .bind(calendar_uri)
                .execute(&self.pool)
                .await
                .map_err(db)?;
        Ok(done.rows_affected() > 0)
    }

    /// Cheapest possible round trip, for a readiness probe. Acquiring the
    /// connection is the part that matters; the query is incidental.
    pub async fn ping(&self) -> Result<()> {
        sqlx::query_scalar::<_, i32>("SELECT 1")
            .fetch_one(&self.pool)
            .await
            .map_err(db)?;
        Ok(())
    }
}

impl PgStore {
    /// One row, found by whichever column the caller has. The column name is
    /// never user input -- it is one of two literals chosen here -- so the
    /// format is not an injection surface, and parameterising a column name
    /// is not something Postgres allows anyway.
    async fn one_link(
        &self,
        column: &str,
        calendar_uri: &str,
        value: &str,
    ) -> Result<Option<Link>> {
        let sql = format!(
            "SELECT calendar_uri, href, uid, notion_page_id, state, etag_we_wrote, notion_edited \
             FROM event_link WHERE calendar_uri = $1 AND {column} = $2"
        );
        let row = sqlx::query(&sql)
            .bind(calendar_uri)
            .bind(value)
            .fetch_optional(&self.pool)
            .await
            .map_err(db)?;

        let Some(row) = row else { return Ok(None) };
        let raw: String = row.try_get("state").map_err(db)?;
        Ok(Some(Link {
            calendar_uri: row.try_get("calendar_uri").map_err(db)?,
            href: row.try_get("href").map_err(db)?,
            uid: row.try_get("uid").map_err(db)?,
            notion_page_id: row.try_get("notion_page_id").map_err(db)?,
            state: state_from_db(&raw)?,
            etag_we_wrote: row.try_get("etag_we_wrote").map_err(db)?,
            notion_edited: row.try_get("notion_edited").map_err(db)?,
        }))
    }
}

#[async_trait]
impl Store for PgStore {
    async fn token(&self, collection: &str) -> Result<Option<String>> {
        sqlx::query_scalar("SELECT token FROM sync_cursor WHERE collection = $1")
            .bind(collection)
            .fetch_optional(&self.pool)
            .await
            .map_err(db)
    }

    async fn set_token(&self, collection: &str, token: &str) -> Result<()> {
        sqlx::query(
            "INSERT INTO sync_cursor (collection, token) VALUES ($1, $2) \
             ON CONFLICT (collection) DO UPDATE SET token = EXCLUDED.token",
        )
        .bind(collection)
        .bind(token)
        .execute(&self.pool)
        .await
        .map_err(db)?;
        Ok(())
    }

    async fn link_by_href(&self, calendar_uri: &str, href: &str) -> Result<Option<Link>> {
        self.one_link("href", calendar_uri, href).await
    }

    async fn link_by_uid(&self, calendar_uri: &str, uid: &str) -> Result<Option<Link>> {
        self.one_link("uid", calendar_uri, uid).await
    }

    async fn put_link(&self, link: &Link) -> Result<()> {
        sqlx::query(
            "INSERT INTO event_link \
               (calendar_uri, href, uid, notion_page_id, state, etag_we_wrote, notion_edited) \
             VALUES ($1, $2, $3, $4, $5, $6, $7) \
             ON CONFLICT (calendar_uri, href) DO UPDATE SET \
               uid            = EXCLUDED.uid, \
               notion_page_id = EXCLUDED.notion_page_id, \
               state          = EXCLUDED.state, \
               etag_we_wrote  = EXCLUDED.etag_we_wrote, \
               notion_edited  = EXCLUDED.notion_edited",
        )
        .bind(&link.calendar_uri)
        .bind(&link.href)
        .bind(&link.uid)
        .bind(&link.notion_page_id)
        .bind(state_to_db(link.state))
        .bind(&link.etag_we_wrote)
        .bind(link.notion_edited)
        .execute(&self.pool)
        .await
        .map_err(db)?;
        Ok(())
    }

    async fn target(&self, calendar_uri: &str) -> Result<Option<NotionTarget>> {
        let row = sqlx::query(
            "SELECT data_source_id, prop_title, prop_date, prop_notes, prop_location, prop_uid \
             FROM notion_target WHERE calendar_uri = $1",
        )
        .bind(calendar_uri)
        .fetch_optional(&self.pool)
        .await
        .map_err(db)?;

        let Some(row) = row else { return Ok(None) };
        Ok(Some(NotionTarget {
            data_source_id: row.try_get("data_source_id").map_err(db)?,
            prop_title: row.try_get("prop_title").map_err(db)?,
            prop_date: row.try_get("prop_date").map_err(db)?,
            prop_notes: row.try_get("prop_notes").map_err(db)?,
            prop_location: row.try_get("prop_location").map_err(db)?,
            prop_uid: row.try_get("prop_uid").map_err(db)?,
        }))
    }

    async fn set_target(&self, calendar_uri: &str, target: &NotionTarget) -> Result<()> {
        sqlx::query(
            "INSERT INTO notion_target \
               (calendar_uri, data_source_id, prop_title, prop_date, prop_notes, prop_location, prop_uid) \
             VALUES ($1, $2, $3, $4, $5, $6, $7) \
             ON CONFLICT (calendar_uri) DO UPDATE SET \
               data_source_id = EXCLUDED.data_source_id, \
               prop_title     = EXCLUDED.prop_title, \
               prop_date      = EXCLUDED.prop_date, \
               prop_notes     = EXCLUDED.prop_notes, \
               prop_location  = EXCLUDED.prop_location, \
               prop_uid       = EXCLUDED.prop_uid",
        )
        .bind(calendar_uri)
        .bind(&target.data_source_id)
        .bind(&target.prop_title)
        .bind(&target.prop_date)
        .bind(&target.prop_notes)
        .bind(&target.prop_location)
        .bind(&target.prop_uid)
        .execute(&self.pool)
        .await
        .map_err(db)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every variant survives the trip through text and back. The point is the
    /// pair, not either half: a typo in one direction only shows up here.
    #[test]
    fn state_mapping_is_a_bijection() {
        for state in [LinkState::Creating, LinkState::Linked, LinkState::Archived] {
            assert_eq!(state_from_db(state_to_db(state)).unwrap(), state);
        }
    }

    #[test]
    fn unknown_state_text_is_rejected() {
        let err = state_from_db("Linked").unwrap_err();
        assert!(matches!(err, Error::Storage(_)), "got {err:?}");
    }
}
