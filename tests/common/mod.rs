// Compiled into every integration binary; not every one of them will use all
// of it. A crate per concern would be more structure than a test harness
// earns.
#![allow(dead_code)]

//! Shared harness.
//!
//! Each test gets its own Postgres schema, pinned through the connection
//! string, so `cargo test`'s default parallelism is safe: the tables are not
//! shared, so one test truncating or upserting cannot be seen by another. The
//! `notion_target` table makes this non-negotiable rather than merely tidy --
//! it holds exactly one row by construction, so two tests sharing a schema
//! would be two tests fighting over the same row.

use notion_bridge::store::PgStore;
use sqlx::postgres::PgPoolOptions;

pub fn database_url() -> String {
    std::env::var("DATABASE_URL")
        .unwrap_or_else(|_| "postgres://postgres:bench@127.0.0.1:55432/bridge_store".into())
}

/// A store pinned to a private schema, which is dropped when the test ends.
pub struct TestDb {
    pub store: PgStore,
    pub pool: sqlx::PgPool,
    pub schema: String,
    url: String,
}

impl std::ops::Deref for TestDb {
    type Target = PgStore;
    fn deref(&self) -> &PgStore {
        &self.store
    }
}

impl Drop for TestDb {
    /// Drops the schema when the test ends, *however* it ends.
    ///
    /// A `DROP SCHEMA` line at the bottom of each test would not run when an
    /// assertion fails: the panic unwinds straight past it, leaking exactly
    /// the schemas a failing run produces most of. caldav-rs accumulated 76
    /// of them and 32MB that way before anyone looked.
    fn drop(&mut self) {
        let (schema, url) = (self.schema.clone(), self.url.clone());
        // Drop runs outside any async context, so the cleanup gets its own
        // runtime on its own thread. Blocking here is fine: it is the end of
        // the test.
        std::thread::spawn(move || {
            if let Ok(rt) = tokio::runtime::Runtime::new() {
                rt.block_on(async {
                    if let Ok(pool) = PgPoolOptions::new().max_connections(1).connect(&url).await {
                        let _ = sqlx::raw_sql(&format!("DROP SCHEMA IF EXISTS {schema} CASCADE"))
                            .execute(&pool)
                            .await;
                    }
                });
            }
        })
        .join()
        .ok();
    }
}

/// A migrated store in a fresh schema.
pub async fn db() -> TestDb {
    let td = raw().await;
    td.store.migrate().await.expect("migration must succeed");
    td
}

/// A fresh schema with the migration *not* yet run, for tests that want to
/// drive `migrate` themselves.
pub async fn raw() -> TestDb {
    let url = database_url();
    let schema = format!("t{}", uuid::Uuid::new_v4().simple());

    let admin = PgPoolOptions::new()
        .max_connections(1)
        .connect(&url)
        .await
        .expect("Postgres must be running -- see the task notes for the DSN");
    sqlx::raw_sql(&format!("CREATE SCHEMA {schema}"))
        .execute(&admin)
        .await
        .unwrap();
    admin.close().await;

    // search_path through the connection string rather than `after_connect`:
    // the callback form runs into sqlx's "Executor is not general enough"
    // lifetime error, and this needs no closure at all. It also applies to
    // every connection the pool opens later, including ones created after a
    // reconnect, which a one-shot setup statement would not.
    let sep = if url.contains('?') { '&' } else { '?' };
    let scoped = format!("{url}{sep}options=-c%20search_path%3D{schema}");
    let pool = PgPoolOptions::new()
        .max_connections(4)
        .connect(&scoped)
        .await
        .unwrap();

    TestDb {
        store: PgStore::new(pool.clone()),
        pool,
        schema,
        url,
    }
}
