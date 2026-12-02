//! One pass against a real calendar, with Notion replaced by a log line.
//!
//! Useful beyond this first test: it answers "what would the bridge do?"
//! without touching anyone's workspace, which is the question you want
//! answered before pointing it at a real one.
//!
//!   DATABASE_URL=… CALDAV_BASE_URL=… CALDAV_USERNAME=… CALDAV_PASSWORD=… \
//!   CALDAV_COLLECTION=… cargo run --example dry_run

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use notion_bridge::bridge::Bridge;
use notion_bridge::caldav::{CaldavClient, CaldavConfig};
use notion_bridge::ports::{Notion, Result, Store};
use notion_bridge::store::PgStore;
use notion_bridge::types::{EventFields, NotionTarget};

struct LoggingNotion;

#[async_trait]
impl Notion for LoggingNotion {
    async fn ensure_target(
        &self,
        _parent: &str,
        _database_id: Option<&str>,
    ) -> Result<NotionTarget> {
        Ok(NotionTarget {
            data_source_id: "dry-run".into(),
            prop_title: "t".into(),
            prop_date: "d".into(),
            prop_notes: "n".into(),
            prop_location: "l".into(),
            prop_uid: "u".into(),
        })
    }
    async fn find_by_uid(&self, _t: &NotionTarget, _uid: &str) -> Result<Option<String>> {
        Ok(None)
    }
    async fn create_page(&self, _t: &NotionTarget, f: &EventFields) -> Result<String> {
        println!("  would CREATE  {}  {}  {}", f.uid, f.start, f.summary);
        Ok(format!("dry-{}", f.uid))
    }
    async fn update_page(&self, _t: &NotionTarget, page: &str, f: &EventFields) -> Result<()> {
        println!("  would UPDATE  {page}  {}", f.summary);
        Ok(())
    }
    async fn archive_page(&self, page: &str) -> Result<()> {
        println!("  would ARCHIVE {page}");
        Ok(())
    }
    async fn changed_since(
        &self,
        _t: &NotionTarget,
        _since: Option<DateTime<Utc>>,
    ) -> Result<Vec<(String, EventFields, DateTime<Utc>)>> {
        Ok(vec![])
    }
}

#[tokio::main]
async fn main() -> std::result::Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info,sqlx=warn".into()),
        )
        .init();

    let store = PgStore::connect(&std::env::var("DATABASE_URL")?).await?;
    let config = CaldavConfig::from_env()?;
    let collection = config.collection.clone();
    let calendar = CaldavClient::new(config)?;
    let notion = LoggingNotion;
    let target = notion.ensure_target("dry-run", None).await?;

    let before = store.token(&collection).await?;
    println!("token before: {before:?}");

    let bridge = Bridge {
        calendar_uri: &collection,
        notion: &notion,
        store: &store,
        target: &target,
        log: None,
    };
    let handler = |c: &notion_bridge::types::Change| {
        let c = c.clone();
        let bridge = Bridge {
            calendar_uri: bridge.calendar_uri,
            notion: bridge.notion,
            store: bridge.store,
            target: bridge.target,
            log: None,
        };
        async move { bridge.apply(&c).await }
    };
    let applied = notion_bridge::sync::sync_once(&calendar, &store, &collection, &handler).await?;
    println!("changes applied: {applied}");

    println!("token after:  {:?}", store.token(&collection).await?);
    Ok(())
}
