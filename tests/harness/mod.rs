//! The two ends, for real.
//!
//! The calendar is a `caldav-rs` process on a socket, with its own Postgres
//! database, talked to by the bridge's own `CaldavClient` over HTTP. The
//! Notion side is [`mock_notion`], also on a socket, talked to by the bridge's
//! own `NotionClient` over `reqwest`. Nothing in between is a trait object
//! standing in for a network.
//!
//! That is the point of this suite. The 101 unit tests in `src/` fake both
//! ends, so every one of them asserts that the bridge is consistent with the
//! test's own idea of what a calendar and a workspace do. None of them can
//! catch the two ends disagreeing, and the invariants worth having are
//! exactly the ones no single component can be wrong about on its own.

#![allow(dead_code)]

pub mod mock_notion;

use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use notion_bridge::bridge::{self, Bridge};
use notion_bridge::caldav::{CaldavClient, CaldavConfig};
use notion_bridge::notion::{NotionClient, ReqwestHttp};
use notion_bridge::ports::{Calendar, Error, Notion, Result, Store};
use notion_bridge::store::PgStore;
use notion_bridge::sync;
use notion_bridge::types::{Change, EventFields, Link, NotionTarget, SyncBatch};
use sqlx::postgres::PgPoolOptions;
use tokio::sync::{Semaphore, SemaphorePermit};

use crate::common::TestDb;

/// How many harnesses may exist at once.
///
/// Each one is a `caldav-rs` with a pool of 16 connections, a bridge store
/// with 4, and an admin connection. The server runs at `max_connections=200`
/// and is shared with whatever else is on the machine, so this is a ceiling
/// rather than a throttle: eleven at once would be 231 and the failure would
/// read as "the bridge cannot reach Postgres", which is the wrong lesson.
static HARNESSES: Semaphore = Semaphore::const_new(4);

/// Where to connect to create and drop the per-test databases. Overridable
/// because the default is a local convenience, not a property of the tests:
/// CI has its own Postgres on 5432 with different credentials, and hard-coding
/// 55432 here is one of the two reasons this suite could never run there.
fn maintenance_url() -> String {
    std::env::var("NB_TEST_PG_URL")
        .unwrap_or_else(|_| "postgres://postgres:bench@127.0.0.1:55432/postgres".into())
}

/// The same server, with `{database}` to be filled in per test.
fn database_url(database: &str) -> String {
    let base = maintenance_url();
    match base.rfind('/') {
        Some(i) => format!("{}/{database}", &base[..i]),
        None => format!("{base}/{database}"),
    }
}

fn caldav_binary() -> String {
    // No default path. The old one was absolute and pointed into one
    // developer's home directory, so the suite was unrunnable anywhere else --
    // including CI, where it failed every build and, because Build & Push is
    // gated on this job, silently stopped every image from being published.
    std::env::var("CALDAV_RS_BIN").unwrap_or_default()
}

// ---------------------------------------------------------------------------
// caldav-rs, as a process
// ---------------------------------------------------------------------------

pub struct CaldavServer {
    child: Child,
    database: String,
    pub base_url: String,
    pub collection: String,
    pub username: String,
    pub password: String,
}

impl CaldavServer {
    pub async fn start() -> CaldavServer {
        let bin = caldav_binary();
        assert!(
            !bin.is_empty() && std::path::Path::new(&bin).exists(),
            "CALDAV_RS_BIN must point at a caldav-rs binary (got {bin:?}). \
             Locally: `cd ../caldav-rs && cargo build --release` then \
             `export CALDAV_RS_BIN=$PWD/target/release/caldav-rs`."
        );

        let database = format!("nb_inv_{}", uuid::Uuid::new_v4().simple());
        {
            let admin = PgPoolOptions::new()
                .max_connections(1)
                .connect(&maintenance_url())
                .await
                .unwrap_or_else(|e| {
                    panic!("Postgres must be reachable at {}: {e}", maintenance_url())
                });
            sqlx::raw_sql(&format!("CREATE DATABASE {database}"))
                .execute(&admin)
                .await
                .expect("the calendar must get a database of its own");
            admin.close().await;
        }
        let url = database_url(&database);

        // A username with no dashes: it ends up inside an href, and the
        // collection path is compared literally all over this suite.
        let username = format!("u{}", uuid::Uuid::new_v4().simple());
        let password = "a long passphrase".to_string();
        let collection = format!("/calendars/{username}/work/");

        // `adduser` migrates on the way past, so the server below starts
        // against a schema that is already there.
        let out = {
            let (bin, url, username, password) =
                (bin.clone(), url.clone(), username.clone(), password.clone());
            tokio::task::spawn_blocking(move || {
                Command::new(&bin)
                    .args(["adduser", &username, &password, "work"])
                    .env("DATABASE_URL", &url)
                    .output()
            })
            .await
            .expect("the blocking task runs")
            .expect("caldav-rs adduser must be runnable")
        };
        assert!(
            out.status.success(),
            "caldav-rs adduser failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );

        let port = free_port();
        let child = Command::new(&bin)
            .env("DATABASE_URL", &url)
            .env("BIND", format!("127.0.0.1:{port}"))
            .env("RUST_LOG", "warn")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("caldav-rs must be spawnable");

        let base_url = format!("http://127.0.0.1:{port}");
        wait_for(&base_url).await;

        CaldavServer {
            child,
            database,
            base_url,
            collection,
            username,
            password,
        }
    }

    pub fn config(&self) -> CaldavConfig {
        CaldavConfig {
            base_url: self.base_url.clone(),
            username: self.username.clone(),
            password: self.password.clone(),
            collection: self.collection.clone(),
        }
    }
}

impl Drop for CaldavServer {
    /// Kill first, then drop the database. The other order leaves sixteen
    /// open connections holding it, and `DROP DATABASE` answers "is being
    /// accessed by other users" -- which is how a run leaves a database
    /// behind for every test in it.
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let database = self.database.clone();
        std::thread::spawn(move || {
            if let Ok(rt) = tokio::runtime::Runtime::new() {
                rt.block_on(async {
                    if let Ok(admin) = PgPoolOptions::new()
                        .max_connections(1)
                        .connect(&maintenance_url())
                        .await
                    {
                        let _ = sqlx::raw_sql(&format!(
                            "DROP DATABASE IF EXISTS {database} WITH (FORCE)"
                        ))
                        .execute(&admin)
                        .await;
                    }
                });
            }
        })
        .join()
        .ok();
    }
}

/// Bind, read the port, let go. There is a window between letting go and the
/// server binding; nothing else on this machine is handing out ephemeral
/// ports fast enough for it to matter, and the alternative is parsing a port
/// out of another process's log.
fn free_port() -> u16 {
    let l = std::net::TcpListener::bind("127.0.0.1:0").expect("a port must be available");
    l.local_addr().expect("a bound listener has an addr").port()
}

async fn wait_for(base_url: &str) {
    let client = reqwest::Client::new();
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if client.get(base_url).send().await.is_ok() {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "caldav-rs never came up on {base_url}"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

// ---------------------------------------------------------------------------
// The phone
// ---------------------------------------------------------------------------

/// A calendar client that is not the bridge: whatever put the event there in
/// the first place. Separate from `CaldavClient` on purpose -- using the
/// bridge's own client to stage the fixture would mean a bug in it could
/// cancel itself out.
pub struct Phone {
    http: reqwest::Client,
    base_url: String,
    auth: String,
}

impl Phone {
    fn new(server: &CaldavServer) -> Phone {
        use base64::Engine;
        let raw = format!("{}:{}", server.username, server.password);
        Phone {
            http: reqwest::Client::new(),
            base_url: server.base_url.clone(),
            auth: format!(
                "Basic {}",
                base64::engine::general_purpose::STANDARD.encode(raw)
            ),
        }
    }

    pub async fn put(&self, href: &str, ics: &str) -> String {
        let r = self
            .http
            .put(format!("{}{}", self.base_url, href))
            .header("authorization", &self.auth)
            .header("content-type", "text/calendar; charset=utf-8")
            .body(ics.to_string())
            .send()
            .await
            .expect("the calendar answers");
        let status = r.status();
        let etag = r
            .headers()
            .get("etag")
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        assert!(
            status.is_success(),
            "PUT {href} -> {status}: {}",
            r.text().await.unwrap_or_default()
        );
        etag.unwrap_or_default()
    }

    pub async fn delete(&self, href: &str) {
        let r = self
            .http
            .delete(format!("{}{}", self.base_url, href))
            .header("authorization", &self.auth)
            .send()
            .await
            .expect("the calendar answers");
        assert!(r.status().is_success(), "DELETE {href} -> {}", r.status());
    }

    pub async fn get(&self, href: &str) -> Option<String> {
        let r = self
            .http
            .get(format!("{}{}", self.base_url, href))
            .header("authorization", &self.auth)
            .send()
            .await
            .expect("the calendar answers");
        if r.status() == reqwest::StatusCode::NOT_FOUND {
            return None;
        }
        assert!(r.status().is_success(), "GET {href} -> {}", r.status());
        Some(r.text().await.expect("a body"))
    }

    /// One property out of the stored object, unfolded enough for a test to
    /// assert on. Not a parser; it only has to read what this suite writes.
    pub async fn property(&self, href: &str, name: &str) -> Option<String> {
        let body = self.get(href).await?;
        body.replace("\r\n ", "")
            .replace("\n ", "")
            .lines()
            .find_map(|l| l.strip_prefix(&format!("{name}:")).map(str::to_string))
    }
}

// ---------------------------------------------------------------------------
// Counting the calendar
// ---------------------------------------------------------------------------

#[derive(Debug, Default)]
pub struct CalendarCounts {
    pub syncs: AtomicUsize,
    pub gets: AtomicUsize,
    pub puts: AtomicUsize,
    pub deletes: AtomicUsize,
}

impl CalendarCounts {
    pub fn writes(&self) -> usize {
        self.puts.load(Ordering::SeqCst) + self.deletes.load(Ordering::SeqCst)
    }
    pub fn snapshot(&self) -> (usize, usize, usize, usize) {
        (
            self.syncs.load(Ordering::SeqCst),
            self.gets.load(Ordering::SeqCst),
            self.puts.load(Ordering::SeqCst),
            self.deletes.load(Ordering::SeqCst),
        )
    }
}

/// The real client with a tally in front of it. Counting at this seam rather
/// than inside the server is what makes "the bridge wrote nothing" a
/// statement about the bridge.
pub struct CountingCalendar {
    inner: CaldavClient,
    pub counts: Arc<CalendarCounts>,
}

#[async_trait]
impl Calendar for CountingCalendar {
    async fn sync(&self, collection: &str, token: Option<&str>) -> Result<SyncBatch> {
        self.counts.syncs.fetch_add(1, Ordering::SeqCst);
        self.inner.sync(collection, token).await
    }
    async fn get(&self, href: &str) -> Result<Option<(String, String)>> {
        self.counts.gets.fetch_add(1, Ordering::SeqCst);
        self.inner.get(href).await
    }
    async fn put(&self, href: &str, ics: &str, if_match: Option<&str>) -> Result<String> {
        self.counts.puts.fetch_add(1, Ordering::SeqCst);
        self.inner.put(href, ics, if_match).await
    }
    async fn delete(&self, href: &str, if_match: Option<&str>) -> Result<()> {
        self.counts.deletes.fetch_add(1, Ordering::SeqCst);
        self.inner.delete(href, if_match).await
    }
}

// ---------------------------------------------------------------------------
// Crashing on purpose
// ---------------------------------------------------------------------------

/// The real store, with one failure armed.
///
/// A crash is only interesting at the instants the design claims to survive,
/// and those instants are *between two writes* -- which is a thing only the
/// store can be made to do.
pub struct CrashStore<'a> {
    inner: &'a PgStore,
    /// The next `put_link` that would record a Notion page id fails, once.
    /// That is the gap between "Notion made the page" and "the bridge knows
    /// its id", the one the `creating` row exists for.
    fail_next_page_id: AtomicBool,
    /// The next `set_token` fails, once.
    fail_next_token: AtomicBool,
}

impl<'a> CrashStore<'a> {
    pub fn new(inner: &'a PgStore) -> CrashStore<'a> {
        CrashStore {
            inner,
            fail_next_page_id: AtomicBool::new(false),
            fail_next_token: AtomicBool::new(false),
        }
    }
    pub fn crash_before_storing_the_page_id(&self) {
        self.fail_next_page_id.store(true, Ordering::SeqCst);
    }
    pub fn crash_before_storing_the_token(&self) {
        self.fail_next_token.store(true, Ordering::SeqCst);
    }
}

#[async_trait]
impl Store for CrashStore<'_> {
    async fn token(&self, collection: &str) -> Result<Option<String>> {
        self.inner.token(collection).await
    }
    async fn set_token(&self, collection: &str, token: &str) -> Result<()> {
        if self.fail_next_token.swap(false, Ordering::SeqCst) {
            return Err(Error::Storage("the process died here".into()));
        }
        self.inner.set_token(collection, token).await
    }
    async fn link_by_href(&self, calendar_uri: &str, href: &str) -> Result<Option<Link>> {
        self.inner.link_by_href(calendar_uri, href).await
    }
    async fn link_by_uid(&self, calendar_uri: &str, uid: &str) -> Result<Option<Link>> {
        self.inner.link_by_uid(calendar_uri, uid).await
    }
    async fn put_link(&self, link: &Link) -> Result<()> {
        if link.notion_page_id.is_some() && self.fail_next_page_id.swap(false, Ordering::SeqCst) {
            return Err(Error::Storage("the process died here".into()));
        }
        self.inner.put_link(link).await
    }
    async fn target(&self, calendar_uri: &str) -> Result<Option<NotionTarget>> {
        self.inner.target(calendar_uri).await
    }
    async fn set_target(&self, calendar_uri: &str, target: &NotionTarget) -> Result<()> {
        self.inner.set_target(calendar_uri, target).await
    }
}

// ---------------------------------------------------------------------------
// The harness
// ---------------------------------------------------------------------------

pub struct Harness {
    _permit: SemaphorePermit<'static>,
    pub caldav: CaldavServer,
    pub mock: mock_notion::MockNotion,
    pub db: TestDb,
    pub phone: Phone,
    pub calendar: CountingCalendar,
    pub notion: NotionClient<ReqwestHttp>,
    pub target: NotionTarget,
    pub collection: String,
}

pub const PARENT_PAGE: &str = "parent-page-for-the-suite";

impl Harness {
    pub async fn start() -> Harness {
        let permit = HARNESSES.acquire().await.expect("the gate is never closed");
        let caldav = CaldavServer::start().await;
        let mock = mock_notion::MockNotion::start().await;
        let db = crate::common::db().await;
        let phone = Phone::new(&caldav);
        let collection = caldav.collection.clone();
        let calendar = CountingCalendar {
            inner: CaldavClient::new(caldav.config()).expect("the client builds"),
            counts: Arc::new(CalendarCounts::default()),
        };
        let http =
            ReqwestHttp::with_base("test-token", &mock.base_url()).expect("the transport builds");
        let notion = NotionClient::with_http(http, None);
        let target = bridge::ensure_target(&notion, &db.store, &collection, PARENT_PAGE, None)
            .await
            .expect("the database is created from the template");

        Harness {
            _permit: permit,
            caldav,
            mock,
            db,
            phone,
            calendar,
            notion,
            target,
            collection,
        }
    }

    pub fn href(&self, name: &str) -> String {
        format!("{}{name}.ics", self.collection)
    }

    pub async fn token(&self) -> Option<String> {
        self.db.store.token(&self.collection).await.expect("a read")
    }

    pub async fn watermark(&self) -> Option<String> {
        self.db
            .store
            .token(&bridge::notion_cursor_key(&self.collection))
            .await
            .expect("a read")
    }

    /// One pass of the calendar direction, exactly as `main.rs` wires it.
    pub async fn calendar_pass(&self) -> Result<usize> {
        self.calendar_pass_with(&self.db.store, false).await
    }

    /// The same pass, against a store of the caller's choosing, and with the
    /// option of dying *after* a change has been applied -- which is the one
    /// instant `sync_once`'s ordering exists to survive.
    pub async fn calendar_pass_with(
        &self,
        store: &dyn Store,
        die_after_applying: bool,
    ) -> Result<usize> {
        let handler = |change: &Change| {
            let change = change.clone();
            let bridge = Bridge {
                calendar_uri: &self.collection,
                notion: &self.notion,
                store,
                target: &self.target,
                log: None,
            };
            async move {
                bridge.apply(&change).await?;
                if die_after_applying {
                    return Err(Error::Storage("the process died here".into()));
                }
                Ok(())
            }
        };
        sync::sync_once(&self.calendar, store, &self.collection, &handler).await
    }

    /// One pass of the Notion direction.
    pub async fn notion_pass(&self) -> Result<()> {
        bridge::pull_from_notion(
            &self.notion,
            &self.calendar,
            &self.db.store,
            &self.collection,
            &self.target,
            None,
        )
        .await
    }

    /// Both directions, the way the running process does them.
    pub async fn both(&self) -> Result<()> {
        self.calendar_pass().await?;
        self.notion_pass().await
    }

    /// The page the bridge made for this UID, if it made exactly one.
    pub async fn page_for(&self, uid: &str) -> Option<mock_notion::Page> {
        let mut pages = self.mock.live_pages_with_uid(&self.target, uid).await;
        assert!(
            pages.len() <= 1,
            "{} live pages carry UID {uid}; there should be at most one",
            pages.len()
        );
        pages.pop()
    }

    pub fn title_of(&self, page: &mock_notion::Page) -> String {
        mock_notion::plain(
            page.values
                .get(&self.target.prop_title)
                .and_then(|v| v.get("title")),
        )
    }

    pub fn uid_of(&self, page: &mock_notion::Page) -> String {
        mock_notion::plain(
            page.values
                .get(&self.target.prop_uid)
                .and_then(|v| v.get("rich_text")),
        )
    }
}

// ---------------------------------------------------------------------------
// iCalendar, by hand
// ---------------------------------------------------------------------------

/// The smallest real event. Written as text rather than built from
/// `EventFields` so the fixture cannot be wrong in the same way the mapping
/// is.
pub fn vevent(uid: &str, summary: &str, start: &str, end: &str) -> String {
    format!(
        "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//the phone//EN\r\n\
BEGIN:VEVENT\r\nUID:{uid}\r\nDTSTAMP:20260101T000000Z\r\nDTSTART:{start}\r\n\
DTEND:{end}\r\nSUMMARY:{summary}\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n"
    )
}

/// A VEVENT carrying an RRULE and an X- property, so "the calendar keeps what
/// Notion cannot hold" is observable after a round trip.
pub fn recurring_vevent(uid: &str, summary: &str, start: &str, end: &str) -> String {
    format!(
        "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//the phone//EN\r\n\
BEGIN:VEVENT\r\nUID:{uid}\r\nDTSTAMP:20260101T000000Z\r\nDTSTART:{start}\r\n\
DTEND:{end}\r\nSUMMARY:{summary}\r\nRRULE:FREQ=WEEKLY;COUNT=4\r\n\
X-PHONE-COLOUR:blue\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n"
    )
}

/// A task. The bridge has no column for one, and must leave it alone without
/// refusing the batch it arrived in.
pub fn vtodo(uid: &str, summary: &str) -> String {
    format!(
        "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//the phone//EN\r\n\
BEGIN:VTODO\r\nUID:{uid}\r\nDTSTAMP:20260101T000000Z\r\nSUMMARY:{summary}\r\n\
END:VTODO\r\nEND:VCALENDAR\r\n"
    )
}

/// An event with no DTSTART. There is nowhere to put it on a calendar page,
/// and `fields_from_ics` says so by answering `None`.
pub fn dateless_vevent(uid: &str, summary: &str) -> String {
    format!(
        "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//the phone//EN\r\n\
BEGIN:VEVENT\r\nUID:{uid}\r\nDTSTAMP:20260101T000000Z\r\nSUMMARY:{summary}\r\n\
END:VEVENT\r\nEND:VCALENDAR\r\n"
    )
}

pub fn at(s: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(s)
        .expect("a fixture timestamp is well formed")
        .with_timezone(&Utc)
}

/// Fields as the Notion direction would hand them over, for the rare test
/// that wants to drive `push_to_calendar` rather than a whole pass.
pub fn fields(uid: &str, summary: &str, start: DateTime<Utc>) -> EventFields {
    EventFields {
        uid: uid.to_string(),
        summary: summary.to_string(),
        description: String::new(),
        location: String::new(),
        start,
        end: None,
        all_day: false,
    }
}

/// Only here so `Notion` stays in scope for the `&dyn Notion` coercions above.
#[allow(unused)]
fn _assert_object_safe(_: &dyn Notion) {}
