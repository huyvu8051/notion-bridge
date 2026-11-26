//! Keeps a CalDAV calendar and a Notion database saying the same thing.
//!
//! The shape is deliberately boring: it is a CalDAV client, like the calendar
//! app on a phone. It asks the server "what changed since this token?",
//! applies what comes back to Notion, and only then stores the new token.
//! Nothing reaches into the server's database, so the server's schema stays
//! the server's business.

use std::time::Duration;

use notion_bridge::bridge::{self, Bridge};
use notion_bridge::caldav::{CaldavClient, CaldavConfig};
use notion_bridge::notion::NotionClient;
use notion_bridge::ports::Store;
use notion_bridge::store::PgStore;

#[tokio::main]
async fn main() -> std::result::Result<(), Box<dyn std::error::Error>> {
    // Held for the whole of `main` so the batch processors flush on the way
    // out -- which here is a real exit path, since the `select!` below
    // returns on ctrl_c rather than being killed. `None` when no OTLP
    // endpoint is configured, in which case this installed exactly the
    // stdout subscriber the bridge has always had and there is nothing to
    // flush.
    let _otel = notion_bridge::telemetry::init();
    // Registers the observable gauges before the first pass, so that "how far
    // behind is it" has an answer during the window where it is most worth
    // asking: a pod that has just started and has not finished a pass yet.
    notion_bridge::metrics::init();

    // No defaults for any of these. A bridge that starts against whatever
    // happened to be in the environment is a bridge that writes someone
    // else's calendar into someone else's Notion.
    let database_url = std::env::var("DATABASE_URL").map_err(|_| "DATABASE_URL is not set")?;
    let parent_page = std::env::var("NOTION_PARENT_PAGE_ID")
        .map_err(|_| "NOTION_PARENT_PAGE_ID is not set (the page the database is created under)")?;
    let config = CaldavConfig::from_env()?;
    let collection = config.collection.clone();

    let store = PgStore::connect(&database_url).await?;
    let calendar = CaldavClient::new(config)?;

    // The ids are handed to the client so a renamed column is matched by id
    // rather than by name. Without them -- a cold start -- a name is the only
    // thing there is to match on, and that is the one case where it is used.
    let known = store.target().await?;
    let notion = NotionClient::from_env(known)?;
    let target = bridge::ensure_target(&notion, &store, &parent_page).await?;
    tracing::info!(data_source = %target.data_source_id, "notion target ready");

    let handler = |change: &notion_bridge::types::Change| {
        let change = change.clone();
        let bridge = Bridge {
            calendar_uri: &collection,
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
                bridge::pull_from_notion(&notion, &calendar, &store, &collection, &target).await
            {
                tracing::warn!(error = %e, "notion pass failed; retrying");
            }
            tokio::time::sleep(Duration::from_secs(30)).await;
        }
    };

    tracing::info!(collection = %collection, "watching both sides");
    tokio::select! {
        _ = notion_bridge::sync::run(
            &calendar,
            &store,
            &collection,
            Duration::from_secs(30),
            handler,
        ) => {}
        _ = pull => {}
        _ = tokio::signal::ctrl_c() => tracing::info!("stopping"),
    }
    Ok(())
}
