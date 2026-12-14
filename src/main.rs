//! Keeps CalDAV calendars and Notion databases saying the same thing.
//!
//! The shape is deliberately boring: it is a CalDAV client, like the calendar
//! app on a phone. It asks the server "what changed since this token?",
//! applies what comes back to Notion, and only then stores the new token.
//! Nothing reaches into the server's database, so the server's schema stays
//! the server's business.
//!
//! One pair of loops runs per link. They share nothing: each has its own
//! calendar credentials, its own Notion token, its own target and its own two
//! cursors. That is the whole of what multi-tenancy means here, and every
//! piece of it used to be a process-wide constant.

use std::time::Duration;

use notion_bridge::bridge::{self, Bridge};
use notion_bridge::link::Link;
use notion_bridge::notion::NotionClient;
use notion_bridge::ports::Store;
use notion_bridge::store::PgStore;

#[tokio::main]
async fn main() -> std::result::Result<(), Box<dyn std::error::Error>> {
    // Held for the whole of `main` so the batch processors flush on the way
    // out -- which here is a real exit path, since the `select!` below
    // returns on ctrl_c rather than being killed.
    let _otel = notion_bridge::telemetry::init();
    notion_bridge::metrics::init();

    // No defaults. A bridge that starts against whatever happened to be in
    // the environment is a bridge that writes someone else's calendar into
    // someone else's Notion.
    let database_url = std::env::var("DATABASE_URL").map_err(|_| "DATABASE_URL is not set")?;
    let store = PgStore::connect(&database_url).await?;

    // Two configuration sources, and which one is in use is a deployment
    // decision rather than a fallback chain: with PORTAL_DATABASE_URL the
    // links come from what people have linked in the portal, without it from
    // the environment, which is what the bridge has always done and what the
    // current deployment still uses.
    // The bridge's own Google OAuth credentials, shared by every Google link.
    // Absent is not a startup failure: a deployment with only CalDAV links
    // has no use for them, and refusing to start would take those links down
    // over a feature they do not use. A Google link without them fails at its
    // first refresh, which is where the error names what is missing.
    let google_app = (
        std::env::var("GOOGLE_CLIENT_ID").unwrap_or_default(),
        std::env::var("GOOGLE_CLIENT_SECRET").unwrap_or_default(),
    );

    let portal = match std::env::var("PORTAL_DATABASE_URL") {
        Ok(url) if !url.is_empty() => Some(
            sqlx::postgres::PgPoolOptions::new()
                .max_connections(2)
                .connect(&url)
                .await?,
        ),
        _ => None,
    };
    let caldav_base = std::env::var("CALDAV_BASE_URL").unwrap_or_default();
    // Where the per-account CalDAV passwords come from now. The portal used
    // to hold them in a column the bridge read directly; caldav-rs is the
    // single copy since that column was dropped. See caldav_admin.rs.
    let caldav_admin = notion_bridge::caldav_admin::CaldavAdmin::from_env();

    let links = match &portal {
        // Not fatal, and this took a crash loop to get right. The supervisor
        // already treats a failed re-read as "keep going and try again in a
        // minute"; startup was the one place that still treated it as a
        // reason to exit. So the bridge died repeatedly because a *different*
        // service had not run its migration yet -- a dependency on the
        // portal's startup order that nothing in either service declares.
        Some(pool) => {
            match notion_bridge::link::from_portal(
                pool,
                &caldav_base,
                caldav_admin.as_ref(),
                (&google_app.0, &google_app.1),
            )
            .await
            {
                Ok(links) => links,
                Err(e) => {
                    tracing::warn!(error = %e, "could not read links at startup; retrying");
                    Vec::new()
                }
            }
        }
        None => notion_bridge::link::from_env()?,
    };
    if links.is_empty() && portal.is_none() {
        return Err("no links configured; there is nothing to sync".into());
    }
    if links.is_empty() {
        // Not an error with the portal as the source: an account that has
        // linked nothing yet is the normal first state, and exiting would
        // crash-loop a perfectly healthy deployment until someone used it.
        tracing::info!("no links yet; waiting for the portal");
    }

    // Only when the links come from the environment, and that restriction is
    // the whole point.
    //
    // Migration 0002 cannot fill in which calendar the pre-0002 singleton row
    // belonged to, because that lived in `CALDAV_COLLECTION` -- so the
    // backfill claims the unclaimed row for `links.first()`. That is correct
    // when the links *are* the environment's, and actively wrong once they
    // come from the portal: `first()` is then whichever calendar somebody
    // happened to link first, and it would adopt an orphaned row pointing at
    // an unrelated Notion database. A brand-new calendar silently bound to
    // somebody's old data, with nothing to notice it by.
    //
    // Nearly happened: switching this deployment to PORTAL_DATABASE_URL left
    // exactly such a row behind, and the next linked calendar would have
    // taken it.
    if portal.is_none() {
        if let Some(first) = links.first() {
            if store.adopt_legacy_target(first.calendar_uri()).await? {
                tracing::info!(
                    calendar = %first.calendar_uri(),
                    "adopted the pre-0002 notion_target row"
                );
            }
        }
    }

    tracing::info!(links = links.len(), "watching");
    tokio::select! {
        _ = supervise(links, portal, caldav_base, caldav_admin, store.clone(), google_app.clone()) => {}
        _ = tokio::signal::ctrl_c() => tracing::info!("stopping"),
    }
    Ok(())
}

/// Keeps one task per link alive, and keeps the set of links current.
///
/// Re-reading matters more than it looks: without it, a calendar someone adds
/// in the portal does nothing until a human restarts this process, and the
/// portal would be a page that reports success and changes nothing. The same
/// pass stops a link whose Notion grant has since been revoked -- `from_portal`
/// filters those out, so it simply stops appearing.
async fn supervise(
    initial: Vec<Link>,
    portal: Option<sqlx::PgPool>,
    caldav_base: String,
    caldav_admin: Option<notion_bridge::caldav_admin::CaldavAdmin>,
    store: PgStore,
    google_app: (String, String),
) {
    use std::collections::HashMap;
    let mut running: HashMap<String, tokio::task::JoinHandle<()>> = HashMap::new();
    let mut links = initial;

    loop {
        let wanted: std::collections::HashSet<String> =
            links.iter().map(|l| l.calendar_uri().to_string()).collect();

        for link in &links {
            let uri = link.calendar_uri().to_string();
            // `is_finished` and not just presence: a task that returned --
            // because its link stopped with an error -- has to be started
            // again, or one bad pass retires that calendar for good.
            let dead = running.get(&uri).map(|h| h.is_finished()).unwrap_or(true);
            if dead {
                running.remove(&uri);
                tracing::info!(calendar = %uri, "starting link");
                running.insert(
                    uri,
                    tokio::spawn(run_link(link.clone(), store.clone(), portal.clone())),
                );
            }
        }

        running.retain(|uri, handle| {
            if wanted.contains(uri) {
                true
            } else {
                tracing::info!(calendar = %uri, "link removed; stopping");
                handle.abort();
                false
            }
        });

        tokio::time::sleep(Duration::from_secs(60)).await;

        if let Some(pool) = &portal {
            match notion_bridge::link::from_portal(
                pool,
                &caldav_base,
                caldav_admin.as_ref(),
                (&google_app.0, &google_app.1),
            )
            .await
            {
                Ok(fresh) => links = fresh,
                // Kept running on the old set rather than torn down: the
                // portal's database being briefly unreachable is not a reason
                // to stop syncing calendars that are already working.
                Err(e) => {
                    tracing::warn!(error = %e, "could not re-read links; keeping the current set")
                }
            }
        }
    }
}

/// Both directions for one link, forever.
///
/// A failure here is logged and retried rather than taken down the process:
/// with more than one link, one Notion workspace revoking its token must not
/// stop every other calendar from syncing.
async fn run_link(link: Link, store: PgStore, portal: Option<sqlx::PgPool>) {
    let calendar_uri = link.calendar_uri().to_string();
    let connection_id = link.connection_id;
    let google_connection_id = link.destination.google_connection_id();
    if let Err(e) = run_link_inner(link, store, &calendar_uri, portal.clone()).await {
        // A refused token is recorded where somebody will see it, not only
        // logged. The portal shows it and offers the reconnect; this loop is
        // simply the first to find out, and `from_portal` stops selecting
        // the link on the next pass so it is not retried forever.
        if let Some(provider) = refused(e.as_ref()) {
            let id = match provider {
                notion_bridge::ports::Provider::Notion => connection_id,
                notion_bridge::ports::Provider::Google => google_connection_id,
            };
            if let (Some(pool), Some(id)) = (portal.as_ref(), id) {
                if let Err(e) = notion_bridge::link::mark_refused(pool, provider, id).await {
                    tracing::warn!(error = %e, "could not record the refusal");
                }
            }
            tracing::warn!(calendar = %calendar_uri, %provider, error = %e, "grant refused");
            return;
        }
        tracing::error!(calendar = %calendar_uri, error = %e, "link stopped");
    }
}

/// Which grant, if any, a boxed error says was refused.
///
/// By downcast rather than by matching a string: the error crosses a
/// `Box<dyn Error>` on the way out of `run_link_inner`, and matching on the
/// message would break the first time the wording changed -- silently, which
/// is the whole failure mode this is here to end.
///
/// It returns the provider rather than a bool because a link has two grants
/// behind it. Marking the wrong row would tell somebody their Notion
/// connection was dead while the one that actually failed kept being retried.
fn refused(
    e: &(dyn std::error::Error + Send + Sync + 'static),
) -> Option<notion_bridge::ports::Provider> {
    let mut cur: Option<&(dyn std::error::Error + 'static)> = Some(e);
    while let Some(err) = cur {
        if let Some(notion_bridge::ports::Error::Unauthorized(p, _)) =
            err.downcast_ref::<notion_bridge::ports::Error>()
        {
            return Some(*p);
        }
        cur = err.source();
    }
    None
}

async fn run_link_inner(
    link: Link,
    store: PgStore,
    calendar_uri: &str,
    // The portal's pool, for the sync log. Optional for the same reason the
    // links are: the bridge still runs from the environment with no portal
    // behind it, and then there is simply nowhere to write a log.
    portal: Option<sqlx::PgPool>,
) -> std::result::Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let calendar = link.destination.connect()?;
    let calendar = &*calendar;

    // The ids are handed to the client so a renamed column is matched by id
    // rather than by name. Without them -- a cold start -- a name is the only
    // thing there is to match on, and that is the one case where it is used.
    let known = store.target(calendar_uri).await?;
    let notion = NotionClient::with_token(&link.notion_token, known)?;
    let target = bridge::ensure_target(
        &notion,
        &store,
        calendar_uri,
        &link.notion_parent_page,
        link.notion_database_id.as_deref(),
    )
    .await?;
    tracing::info!(
        calendar = %calendar_uri,
        data_source = %target.data_source_id,
        "notion target ready"
    );

    let handler = |change: &notion_bridge::types::Change| {
        let change = change.clone();
        let bridge = Bridge {
            calendar_uri,
            notion: &notion,
            store: &store,
            target: &target,
            log: portal.as_ref(),
        };
        async move { bridge.apply(&change).await }
    };

    // The other direction, on its own timer. Notion has no equivalent of a
    // sync token -- it answers "edited after this timestamp" and nothing
    // else -- so this is a poll, and a poll is the floor rather than a
    // stopgap: a webhook that is never delivered while the bridge is being
    // redeployed loses that change silently, with nothing to notice it by.
    let pull = async {
        loop {
            if let Err(e) = bridge::pull_from_notion(
                &notion,
                calendar,
                &store,
                calendar_uri,
                &target,
                portal.as_ref(),
            )
            .await
            {
                tracing::warn!(calendar = %calendar_uri, error = %e, "notion pass failed; retrying");
            }
            tokio::time::sleep(Duration::from_secs(30)).await;
        }
    };

    tokio::select! {
        _ = notion_bridge::sync::run(
            calendar,
            &store,
            calendar_uri,
            Duration::from_secs(30),
            handler,
        ) => {}
        _ = pull => {}
    }
    Ok(())
}
