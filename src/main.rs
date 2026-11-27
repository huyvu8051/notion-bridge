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
use notion_bridge::caldav::CaldavClient;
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

    let links = notion_bridge::link::from_env()?;
    if links.is_empty() {
        return Err("no links configured; there is nothing to sync".into());
    }

    // Migration 0002 cannot fill in which calendar the old singleton row
    // belonged to, because that lived in an environment variable. Done once,
    // and said out loud: a silent rewrite of a row that decides which Notion
    // database a calendar writes into is not something to discover later.
    if let Some(first) = links.first() {
        if store.adopt_legacy_target(first.calendar_uri()).await? {
            tracing::info!(
                calendar = %first.calendar_uri(),
                "adopted the pre-0002 notion_target row"
            );
        }
    }

    let mut tasks = Vec::new();
    for link in links {
        tasks.push(tokio::spawn(run_link(link, store.clone())));
    }

    tracing::info!(links = tasks.len(), "watching");
    tokio::select! {
        _ = futures_util::future::join_all(&mut tasks) => {}
        _ = tokio::signal::ctrl_c() => tracing::info!("stopping"),
    }
    for t in tasks {
        t.abort();
    }
    Ok(())
}

/// Both directions for one link, forever.
///
/// A failure here is logged and retried rather than taken down the process:
/// with more than one link, one Notion workspace revoking its token must not
/// stop every other calendar from syncing.
async fn run_link(link: Link, store: PgStore) {
    let calendar_uri = link.calendar_uri().to_string();
    if let Err(e) = run_link_inner(link, store, &calendar_uri).await {
        tracing::error!(calendar = %calendar_uri, error = %e, "link stopped");
    }
}

async fn run_link_inner(
    link: Link,
    store: PgStore,
    calendar_uri: &str,
) -> std::result::Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let calendar = CaldavClient::new(link.calendar.clone())?;

    // The ids are handed to the client so a renamed column is matched by id
    // rather than by name. Without them -- a cold start -- a name is the only
    // thing there is to match on, and that is the one case where it is used.
    let known = store.target(calendar_uri).await?;
    let notion = NotionClient::with_token(&link.notion_token, known)?;
    let target =
        bridge::ensure_target(&notion, &store, calendar_uri, &link.notion_parent_page).await?;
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
            if let Err(e) =
                bridge::pull_from_notion(&notion, &calendar, &store, calendar_uri, &target).await
            {
                tracing::warn!(calendar = %calendar_uri, error = %e, "notion pass failed; retrying");
            }
            tokio::time::sleep(Duration::from_secs(30)).await;
        }
    };

    tokio::select! {
        _ = notion_bridge::sync::run(
            &calendar,
            &store,
            calendar_uri,
            Duration::from_secs(30),
            handler,
        ) => {}
        _ = pull => {}
    }
    Ok(())
}
