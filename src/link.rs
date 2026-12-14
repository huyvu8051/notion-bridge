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

/// Every link the portal has recorded that is fit to sync.
///
/// The filtering is the interesting part, and each clause is a failure that
/// would otherwise be silent:
///
/// - `token_invalid_since IS NULL` skips a connection Notion has refused.
///   Retrying a revoked grant achieves nothing and buries the real errors
///   under 401s; the portal already shows the user how to repair it.
/// - `caldav_username` must be present. An account that has signed in but
///   never opened its page has no principal yet, so a link under it would
///   authenticate as nobody and 401 every pass.
///
/// The password is not in this query and cannot be: the portal dropped its
/// copy in `0008_password_lives_in_caldav`, because caldav-rs stores the
/// password rather than a digest and is therefore the one place that can
/// answer for it. Selecting `a.caldav_password` is what this function did
/// until that column was dropped underneath it, and the symptom was every
/// re-read failing while the bridge went on using credentials it had cached
/// before the rotation.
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
        "SELECT l.caldav_calendar_uri, l.notion_parent_page, l.notion_database_id,
                l.google_calendar_id,
                a.caldav_username,
                c.id AS connection_id, c.access_token,
                g.id AS google_connection_id, g.refresh_token
         FROM calendar_link l
         JOIN account a ON a.id = l.account_id
         JOIN notion_connection c ON c.id = l.notion_connection_id
         LEFT JOIN google_connection g ON g.id = l.google_connection_id
         WHERE c.token_invalid_since IS NULL
           AND (l.google_connection_id IS NULL OR g.token_invalid_since IS NULL)
           AND (l.caldav_calendar_uri IS NULL OR a.caldav_username IS NOT NULL)
         ORDER BY l.created_at",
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

    // Only the CalDAV links need one, and a Google row's username is NULL.
    let usernames: Vec<String> = rows
        .iter()
        .filter(|r| r.get::<Option<String>, _>("caldav_calendar_uri").is_some())
        .map(|r| r.get("caldav_username"))
        .collect();
    let passwords = admin.passwords(&usernames).await;

    Ok(rows
        .into_iter()
        .filter_map(|r| {
            let destination = match r.get::<Option<String>, _>("google_calendar_id") {
                Some(calendar_id) => Destination::Google(GoogleConfig {
                    calendar_id,
                    refresh_token: r.get("refresh_token"),
                    client_id: google_app.0.to_string(),
                    client_secret: google_app.1.to_string(),
                    connection_id: r.get("google_connection_id"),
                }),
                None => {
                    // A CalDAV link needs a password the portal does not
                    // hold; a Google link needs none, which is why the
                    // lookup is here rather than around the whole row.
                    let username: String = r.get("caldav_username");
                    let password = passwords.get(&username)?.clone();
                    Destination::Caldav(CaldavConfig {
                        base_url: caldav_base_url.to_string(),
                        username,
                        password,
                        collection: r.get("caldav_calendar_uri"),
                    })
                }
            };
            Some(Link {
                destination,
                notion_token: r.get("access_token"),
                notion_parent_page: r
                    .get::<Option<String>, _>("notion_parent_page")
                    .unwrap_or_default(),
                notion_database_id: r.get("notion_database_id"),
                connection_id: r.get("connection_id"),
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
