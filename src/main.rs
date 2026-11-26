//! Keeps a CalDAV calendar and a Notion database saying the same thing.
//!
//! The shape is deliberately boring: it is a CalDAV client, like the calendar
//! app on a phone. It asks the server "what changed since this token?",
//! applies what comes back to Notion, and only then stores the new token.
//! Nothing reaches into the server's database, so the server's schema stays
//! the server's business.

pub mod caldav;
pub mod mapping;
pub mod ports;
pub mod sync;
pub mod types;

use std::sync::Mutex;
use std::time::Duration;

use async_trait::async_trait;

use crate::caldav::{CaldavClient, CaldavConfig};
use crate::ports::{Result, Store};
use crate::types::{Change, ChangeKind, Link, NotionTarget};

#[tokio::main]
async fn main() -> std::result::Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info,sqlx=warn".into()),
        )
        .init();

    // The CalDAV half is implemented; the Notion half is not. Running without
    // the configuration says so and stops, rather than failing inside the
    // first request with a blank password.
    let config = match CaldavConfig::from_env() {
        Ok(c) => c,
        Err(e) => {
            tracing::info!(
                "notion-bridge: {e}; set CALDAV_BASE_URL, CALDAV_USERNAME, \
                 CALDAV_PASSWORD and CALDAV_COLLECTION to run the calendar half"
            );
            return Ok(());
        }
    };

    let collection = config.collection.clone();
    let client = CaldavClient::new(config)?;
    // Not durable, on purpose. Writing the token to Postgres belongs with the
    // rest of the store, and a half-real one here would be worse than an
    // obviously temporary one: it would look like it survived a restart.
    let store = MemoryStore::default();

    tracing::info!(%collection, "watching the calendar; changes are logged, not yet applied to Notion");
    tokio::select! {
        _ = sync::run(&client, &store, &collection, Duration::from_secs(30), log_change) => {}
        _ = tokio::signal::ctrl_c() => tracing::info!("stopping"),
    }
    Ok(())
}

/// The seam the Notion side plugs into. For now it only says what arrived.
fn log_change(change: &Change) -> std::future::Ready<Result<()>> {
    match &change.kind {
        ChangeKind::Present { ics, etag } => {
            tracing::info!(href = %change.href, %etag, bytes = ics.len(), "present")
        }
        ChangeKind::Gone => tracing::info!(href = %change.href, "gone"),
    }
    std::future::ready(Ok(()))
}

/// Enough `Store` to drive the loop in one process. The link and target halves
/// belong with the Postgres store and are not written here.
#[derive(Default)]
struct MemoryStore {
    token: Mutex<Option<String>>,
}

#[async_trait]
impl Store for MemoryStore {
    async fn token(&self, _collection: &str) -> Result<Option<String>> {
        Ok(self.token.lock().unwrap().clone())
    }
    async fn set_token(&self, _collection: &str, token: &str) -> Result<()> {
        *self.token.lock().unwrap() = Some(token.to_string());
        Ok(())
    }
    async fn link(&self, _calendar_uri: &str, _uid: &str) -> Result<Option<Link>> {
        Ok(None)
    }
    async fn put_link(&self, _link: &Link) -> Result<()> {
        Ok(())
    }
    async fn target(&self) -> Result<Option<NotionTarget>> {
        Ok(None)
    }
    async fn set_target(&self, _target: &NotionTarget) -> Result<()> {
        Ok(())
    }
}
