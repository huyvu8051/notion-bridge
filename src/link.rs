//! One calendar bound to one Notion database, with the credentials for both.
//!
//! This is the unit the bridge works in. Before it existed, every one of
//! these was a process-wide environment variable, which is why the bridge
//! could serve exactly one of each.

use crate::caldav::{CaldavClient, CaldavConfig};
use crate::google::{GoogleClient, GoogleConfig};
use crate::ports::{Calendar, Error, Result};

/// What a link syncs against, on the side that is not Notion.
///
/// Configuration, not a built client. A link is a row read from the portal and
/// building a client from it can fail on a bad credential; keeping the two
/// apart is what lets `Link` stay `Clone + Debug`, and what lets that failure
/// be reported against the link that caused it instead of taking down the
/// process that holds all of them.
///
#[derive(Clone, Debug)]
pub enum Destination {
    Caldav(CaldavConfig),
    Google(GoogleConfig),
}

impl Destination {
    /// This link's identity. `sync_cursor`, `event_link` and `notion_target`
    /// are all keyed by it, so it has to be stable for the life of the link
    /// and unique across providers.
    ///
    /// CalDAV keeps the bare collection path it has always used -- giving it
    /// a scheme prefix now would orphan every row already written under the
    /// old form. Google uses its calendar id as-is, and the two cannot
    /// collide: a CalDAV collection path always starts with `/` and a Google
    /// calendar id never does. A third provider whose ids could start with a
    /// slash would need a prefix, and would have to introduce one without
    /// disturbing these.
    pub fn uri(&self) -> &str {
        match self {
            Destination::Caldav(c) => &c.collection,
            Destination::Google(g) => &g.calendar_id,
        }
    }

    /// The `google_connection` row behind this destination, if it has one.
    ///
    /// A refusal has to be written against the grant that was refused, and
    /// the Notion grant is recorded elsewhere on the `Link`.
    pub fn google_connection_id(&self) -> Option<i64> {
        match self {
            Destination::Caldav(_) => None,
            Destination::Google(g) => g.connection_id,
        }
    }

    /// Builds the client for this destination.
    pub fn connect(&self) -> Result<Box<dyn Calendar>> {
        match self {
            Destination::Caldav(c) => Ok(Box::new(CaldavClient::new(c.clone())?)),
            Destination::Google(g) => Ok(Box::new(GoogleClient::new(g.clone())?)),
        }
    }
}

#[derive(Clone, Debug)]
pub struct Link {
    pub destination: Destination,
    /// The Notion integration token for this link. Per link rather than per
    /// process: with OAuth, each account grants its own.
    pub notion_token: String,
    /// The page the Notion database is created under, if it does not exist.
    ///
    /// Empty when `notion_database_id` is set: a database Notion duplicated
    /// during consent already exists and has no page of ours above it.
    pub notion_parent_page: String,
    /// The database Notion duplicated into the workspace, when the portal
    /// recorded one.
    ///
    /// Present means "this one, by id" -- no creating, and no searching by
    /// title, which is the part that could pick the wrong database once a
    /// workspace holds two.
    pub notion_database_id: Option<String>,
    /// The portal's row for this grant, so a refusal can be written back
    /// against the right one. `None` for a link built from the environment,
    /// where there is no portal to tell.
    pub connection_id: Option<i64>,
}

impl Link {
    /// The calendar's collection path, which is this link's identity --
    /// `sync_cursor`, `event_link` and `notion_target` are all keyed by it.
    pub fn calendar_uri(&self) -> &str {
        self.destination.uri()
    }
}

/// Every pair the portal has recorded that is fit to sync.
///
/// The portal stores a `sync_pair` joining two `resource` rows: a Notion
/// database on one side, a calendar on the other. Which provider the calendar
/// belongs to is `resource.kind`, and the grant it is reached through hangs
/// off the same row -- so adding a provider adds a kind and an arm here, not
/// a pair of nullable columns on a table about linkage.
///
/// The filtering is the interesting part, and each clause is a failure that
/// would otherwise be silent:
///
/// - `token_invalid_since IS NULL` skips a grant the provider has refused.
///   Retrying a revoked one achieves nothing and buries the real errors under
///   401s; the portal already shows the user how to repair it. Both sides are
///   checked, because either can be the dead one.
/// - `caldav_username` must be present, for a CalDAV target. An account that
///   has signed in but never opened its page has no principal yet, so a link
///   under it would authenticate as nobody and 401 every pass.
/// - `s.kind = 'notion_database'` because that is the only source this bridge
///   knows how to read. The portal lets a Google calendar be recorded as a
///   source -- the schema allows it and the page offers to connect it -- and
///   carrying it needs a calendar-to-calendar adapter that does not exist.
///   Filtered here rather than skipped in the loop: a row this bridge cannot
///   carry should not be counted among the links it has.
/// - `p.receives_new`, which is the one pair per calendar that carries the
///   calendar-to-source direction -- and, for now, the only one carried at
///   all.
///
///   The portal can record several sources filling one calendar; this
///   bridge cannot yet run them, and the reason is in its own schema rather
///   than in a policy. `sync_cursor.collection` is a PRIMARY KEY,
///   `event_link` is keyed `(calendar_uri, href)`, and `notion_target` has a
///   unique index on `calendar_uri`. Two sources on one calendar would share
///   one cursor and overwrite each other's token, and the calendar-to-Notion
///   pass would see the other source's events as new and copy them back.
///   Not duplicates -- cross-contamination, compounding every thirty
///   seconds.
///
///   Making it work means re-keying those three tables by the pair instead
///   of by the calendar. Until then the extra pairs are recorded and inert,
///   and the portal says so on the row rather than leaving somebody to
///   notice.
///
/// The password is not in this query and cannot be: the portal does not store
/// one. caldav-rs keeps the password rather than a digest and is therefore the
/// one place that can answer for it. Selecting `a.caldav_password` is what
/// this function did until that column was dropped underneath it, and the
/// symptom was every re-read failing while the bridge went on using
/// credentials it had cached before the rotation.
///
/// A link whose password cannot be read is dropped rather than carried with
/// an empty one -- `CaldavConfig` with no password 401s, and a 401 every
/// thirty seconds buries the errors that mean something.
pub async fn from_portal(
    pool: &sqlx::PgPool,
    caldav_base_url: &str,
    admin: Option<&crate::caldav_admin::CaldavAdmin>,
    // The bridge's own Google OAuth client id and secret. They identify this
    // application to Google and are the same for every link, which is why
    // they arrive from the environment rather than from a row.
    google_app: (&str, &str),
) -> Result<Vec<Link>> {
    use sqlx::Row;
    let rows = sqlx::query(
        "SELECT s.external_id AS notion_database_id,
                t.kind        AS target_kind,
                t.external_id AS target_external_id,
                a.caldav_username,
                nc.id AS notion_connection_id, nc.access_token,
                gc.id AS google_connection_id, gc.refresh_token
           FROM sync_pair p
           JOIN resource s ON s.id = p.source_id
           JOIN resource t ON t.id = p.target_id
           JOIN account  a ON a.id = p.account_id
           JOIN notion_connection nc ON nc.id = s.notion_connection_id
           LEFT JOIN google_connection gc ON gc.id = t.google_connection_id
          WHERE s.kind = 'notion_database'
            AND nc.token_invalid_since IS NULL
            AND (t.kind <> 'google_calendar' OR gc.token_invalid_since IS NULL)
            AND (t.kind <> 'caldav_calendar' OR a.caldav_username IS NOT NULL)
            AND p.receives_new
          ORDER BY p.created_at, p.id",
    )
    .fetch_all(pool)
    .await
    .map_err(|e| Error::Storage(e.to_string()))?;

    let Some(admin) = admin else {
        // Not an error with a stack trace, but not silence either: this is
        // the configuration under which the bridge has links and syncs none
        // of them.
        if !rows.is_empty() {
            tracing::warn!(
                links = rows.len(),
                "CALDAV_ADMIN_URL/TOKEN unset: no password can be read, so no link can sync"
            );
        }
        return Ok(Vec::new());
    };

    // Only the CalDAV links need one, and a Google row's username may be NULL.
    let usernames: Vec<String> = rows
        .iter()
        .filter(|r| r.get::<String, _>("target_kind") == "caldav_calendar")
        .filter_map(|r| r.get::<Option<String>, _>("caldav_username"))
        .collect();
    let passwords = admin.passwords(&usernames).await;

    Ok(rows
        .into_iter()
        .filter_map(|r| {
            let kind: String = r.get("target_kind");
            let destination = match kind.as_str() {
                "google_calendar" => Destination::Google(GoogleConfig {
                    calendar_id: r.get("target_external_id"),
                    refresh_token: r.get("refresh_token"),
                    client_id: google_app.0.to_string(),
                    client_secret: google_app.1.to_string(),
                    connection_id: r.get("google_connection_id"),
                }),
                "caldav_calendar" => {
                    // A CalDAV link needs a password the portal does not
                    // hold; a Google link needs none, which is why the
                    // lookup is here rather than around the whole row.
                    let username: String = r.get("caldav_username");
                    let password = passwords.get(&username)?.clone();
                    Destination::Caldav(CaldavConfig {
                        base_url: caldav_base_url.to_string(),
                        username,
                        password,
                        collection: r.get("target_external_id"),
                    })
                }
                // Unreachable while the CHECK constraint holds, and dropped
                // rather than guessed if it ever stops: syncing a row into
                // the wrong provider is worse than not syncing it.
                other => {
                    tracing::warn!(kind = other, "unknown target kind, skipping");
                    return None;
                }
            };
            Some(Link {
                destination,
                notion_token: r.get("access_token"),
                // A pair's source is always a database the portal recorded,
                // so there is no page to create one under. Only `from_env`
                // fills this.
                notion_parent_page: String::new(),
                notion_database_id: Some(r.get("notion_database_id")),
                connection_id: r.get("notion_connection_id"),
            })
        })
        .collect())
}

/// The single link the bridge has always run as, read from the environment.
///
/// Kept because it is what the deployed bridge uses today, and changing the
/// configuration source and the tenancy model in one step would mean a
/// failure in either looks like a failure in the other. When links come from
/// the portal's database this becomes the fallback for a bridge running on
/// its own.
pub fn from_env() -> Result<Vec<Link>> {
    let calendar = CaldavConfig::from_env()?;
    let notion_token = std::env::var("NOTION_TOKEN")
        .map_err(|_| Error::Transport("NOTION_TOKEN is not set".into()))?;
    let notion_parent_page = std::env::var("NOTION_PARENT_PAGE_ID").map_err(|_| {
        Error::Transport(
            "NOTION_PARENT_PAGE_ID is not set (the page the database is created under)".into(),
        )
    })?;
    Ok(vec![Link {
        destination: Destination::Caldav(calendar),
        notion_token,
        notion_parent_page,
        notion_database_id: None,
        connection_id: None,
    }])
}

/// Records that Notion refused this grant.
///
/// Written into the portal's table, which is the one place a person will see
/// it. The bridge is what discovers the refusal -- it is the thing calling
/// Notion every thirty seconds -- and without this the discovery stays in a
/// log nobody reads while the calendar silently stops.
///
/// `WHERE token_invalid_since IS NULL` so the recorded time is when it first
/// failed rather than when it was last retried, which is the difference
/// between "stale since Tuesday" and "stale since just now" on every pass.
pub async fn mark_refused(
    pool: &sqlx::PgPool,
    provider: crate::ports::Provider,
    connection_id: i64,
) -> Result<()> {
    // Two tables with the same column rather than one shared table: the
    // grants have different shapes -- Notion holds an access token that does
    // not expire, Google a refresh token that mints short ones -- and the
    // only thing they have in common is this timestamp.
    let sql = match provider {
        crate::ports::Provider::Notion => {
            "UPDATE notion_connection SET token_invalid_since = now()
             WHERE id = $1 AND token_invalid_since IS NULL"
        }
        crate::ports::Provider::Google => {
            "UPDATE google_connection SET token_invalid_since = now()
             WHERE id = $1 AND token_invalid_since IS NULL"
        }
    };
    sqlx::query(sql)
        .bind(connection_id)
        .execute(pool)
        .await
        .map_err(|e| Error::Storage(e.to_string()))?;
    Ok(())
}
