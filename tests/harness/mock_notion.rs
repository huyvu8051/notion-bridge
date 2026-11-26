//! A Notion that is not Notion.
//!
//! Why this exists rather than reusing `mock-notion` from
//! `notion-caldav-saas-stg/mocks.yaml`: that image serves the API *that*
//! service speaks, and five of the routes this bridge depends on are not in
//! it. In its `src/bin/mock_notion.rs`:
//!
//! - there is no `POST /v1/databases`. Its two databases are `const`s
//!   (`EN_DB`, `DE_DB`). This bridge *creates* its database from a template
//!   and that is the first call it makes.
//! - there is no `PATCH /v1/data_sources/{id}`. Its schema is a `const`, so a
//!   deleted column cannot be put back -- which is the one thing
//!   `ensure_target` exists to do.
//! - properties have **no ids**. Every value in its `schema_json` is keyed and
//!   matched by *name* (`cols.title == "Name"`). This bridge addresses every
//!   column by property id, never by name, and filters by id. Against that
//!   mock every id lookup resolves to nothing.
//! - its query filter understands exactly one shape,
//!   `{property, date: {is_not_empty}}`. `find_by_uid` sends
//!   `{property: <id>, rich_text: {equals}}` and `changed_since` sends
//!   `{timestamp: "last_edited_time", last_edited_time: {after}}`. Both would
//!   fall through its `return true` and match every row -- so `find_by_uid`
//!   would answer "yes, this UID exists" for every UID, which silently
//!   converts every create into an adopt.
//! - it has no `CalDAV UID` column to hold the key in the first place.
//!
//! So it is not a question of pointing at a different base URL. The mock below
//! is the smaller thing: the seven routes this bridge calls, with property ids
//! that are not names, and the two filters it actually sends.
//!
//! Everything the bridge is allowed to be wrong about is wrong here too. In
//! particular `last_edited_time.after` is **exclusive**: Notion's docs do not
//! say, and the exclusive reading is the one that loses an edit, so it is the
//! one worth emulating. `bridge::OVERLAP` is what makes that survivable, and
//! the test for it is only a test if the mock takes the strict side.

#![allow(dead_code)]

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, SecondsFormat, Utc};
use notion_bridge::types::NotionTarget;
use serde_json::{json, Map, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Mutex;

// ---------------------------------------------------------------------------
// What the mock holds
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct Prop {
    pub id: String,
    pub name: String,
    pub kind: String,
}

#[derive(Debug, Clone)]
pub struct Db {
    pub database_id: String,
    pub data_source_id: String,
    pub parent_page_id: String,
    pub title: String,
    pub props: Vec<Prop>,
}

#[derive(Debug, Clone)]
pub struct Page {
    pub id: String,
    pub data_source_id: String,
    /// Keyed by property **id**, holding the value object exactly as it
    /// arrived -- `{"rich_text": [...]}`, `{"date": {...}}`. The name and the
    /// type are put back on the way out, which is how a page read is made to
    /// go through the id walk rather than a name lookup.
    pub values: Map<String, Value>,
    pub last_edited: DateTime<Utc>,
    pub in_trash: bool,
}

/// What the suite measures. `requests` is every HTTP request that reached the
/// socket; the rest are the subsets worth naming.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Stats {
    pub requests: usize,
    pub queries: usize,
    pub creates: usize,
    pub updates: usize,
    pub schema_writes: usize,
}

impl Stats {
    /// Anything that changed the workspace.
    pub fn writes(&self) -> usize {
        self.creates + self.updates + self.schema_writes
    }
}

#[derive(Default)]
pub struct State {
    pub dbs: Vec<Db>,
    pub pages: Vec<Page>,
    pub stats: Stats,
    /// How long a query takes to come back. The answer is computed when the
    /// request arrives and held for this long before being sent, so two
    /// callers inside the window each see the state as it was when they
    /// asked. See [`query`].
    pub query_delay: Duration,
    seq: u64,
}

impl State {
    fn next_id(&mut self, prefix: &str) -> String {
        self.seq += 1;
        format!("{prefix}-{:08}", self.seq)
    }

    fn db(&self, ds_id: &str) -> Option<&Db> {
        self.dbs.iter().find(|d| d.data_source_id == ds_id)
    }
}

// ---------------------------------------------------------------------------
// The server
// ---------------------------------------------------------------------------

pub struct MockNotion {
    addr: SocketAddr,
    state: Arc<Mutex<State>>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for MockNotion {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl MockNotion {
    pub async fn start() -> MockNotion {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("the mock must get a port");
        let addr = listener.local_addr().expect("a bound listener has an addr");
        let state = Arc::new(Mutex::new(State::default()));
        let task = tokio::spawn({
            let state = state.clone();
            async move {
                loop {
                    let Ok((sock, _)) = listener.accept().await else {
                        return;
                    };
                    tokio::spawn(serve(sock, state.clone()));
                }
            }
        });
        MockNotion { addr, state, task }
    }

    pub fn base_url(&self) -> String {
        format!("http://{}", self.addr)
    }

    pub async fn stats(&self) -> Stats {
        self.state.lock().await.stats
    }

    pub async fn reset_stats(&self) {
        self.state.lock().await.stats = Stats::default();
    }

    pub async fn set_query_delay(&self, d: Duration) {
        self.state.lock().await.query_delay = d;
    }

    pub async fn pages(&self) -> Vec<Page> {
        self.state.lock().await.pages.clone()
    }

    pub async fn page(&self, id: &str) -> Option<Page> {
        self.state
            .lock()
            .await
            .pages
            .iter()
            .find(|p| p.id == id)
            .cloned()
    }

    /// Every page carrying this UID, trashed ones included. The suite asks for
    /// all of them precisely so "how many pages exist for one event?" is
    /// answerable -- which is the whole of invariants 4, 5 and 6.
    pub async fn pages_with_uid(&self, target: &NotionTarget, uid: &str) -> Vec<Page> {
        self.state
            .lock()
            .await
            .pages
            .iter()
            .filter(|p| {
                plain(
                    p.values
                        .get(&target.prop_uid)
                        .and_then(|v| v.get("rich_text")),
                ) == uid
            })
            .cloned()
            .collect()
    }

    /// The pages a query would return: not trashed.
    pub async fn live_pages_with_uid(&self, target: &NotionTarget, uid: &str) -> Vec<Page> {
        self.pages_with_uid(target, uid)
            .await
            .into_iter()
            .filter(|p| !p.in_trash)
            .collect()
    }

    /// A person editing the page in Notion, with the `last_edited_time` the
    /// edit lands on stated rather than taken from this machine's clock. Two
    /// edits a few hundred milliseconds apart is not something a test can
    /// arrange any other way.
    pub async fn edit_title(&self, page_id: &str, title: &str, edited: DateTime<Utc>) {
        let mut st = self.state.lock().await;
        let Some(prop) = st
            .dbs
            .iter()
            .flat_map(|d| d.props.iter())
            .find(|p| p.kind == "title")
            .cloned()
        else {
            panic!("no title property exists yet");
        };
        let page = st
            .pages
            .iter_mut()
            .find(|p| p.id == page_id)
            .unwrap_or_else(|| panic!("no page {page_id}"));
        page.values.insert(prop.id, json!({ "title": rich(title) }));
        page.last_edited = edited;
    }

    /// A row typed into the database by hand, with no CalDAV UID on it --
    /// which is what a page authored in Notion really looks like.
    pub async fn author_page(
        &self,
        target: &NotionTarget,
        title: &str,
        start: DateTime<Utc>,
        edited: DateTime<Utc>,
    ) -> String {
        self.insert_page(target, title, None, start, edited).await
    }

    async fn insert_page(
        &self,
        target: &NotionTarget,
        title: &str,
        uid: Option<&str>,
        start: DateTime<Utc>,
        edited: DateTime<Utc>,
    ) -> String {
        let mut st = self.state.lock().await;
        let id = st.next_id("page");
        let mut values = Map::new();
        values.insert(target.prop_title.clone(), json!({ "title": rich(title) }));
        values.insert(
            target.prop_date.clone(),
            json!({ "date": { "start": stamp(start), "end": Value::Null, "time_zone": Value::Null } }),
        );
        if let Some(uid) = uid {
            values.insert(target.prop_uid.clone(), json!({ "rich_text": rich(uid) }));
        }
        st.pages.push(Page {
            id: id.clone(),
            data_source_id: target.data_source_id.clone(),
            values,
            last_edited: edited,
            in_trash: false,
        });
        id
    }
}

// ---------------------------------------------------------------------------
// HTTP/1.1, by hand
// ---------------------------------------------------------------------------

async fn serve(mut sock: TcpStream, state: Arc<Mutex<State>>) {
    let mut buf: Vec<u8> = Vec::new();
    loop {
        // Headers first.
        let head_end = loop {
            if let Some(i) = find(&buf, b"\r\n\r\n") {
                break i + 4;
            }
            let mut chunk = [0u8; 4096];
            match sock.read(&mut chunk).await {
                Ok(0) | Err(_) => return,
                Ok(n) => buf.extend_from_slice(&chunk[..n]),
            }
        };

        let head = String::from_utf8_lossy(&buf[..head_end]).into_owned();
        let mut lines = head.split("\r\n");
        let mut req = lines.next().unwrap_or("").split_whitespace();
        let method = req.next().unwrap_or("").to_string();
        let path = req.next().unwrap_or("").to_string();
        let len: usize = lines
            .find_map(|l| {
                let (k, v) = l.split_once(':')?;
                k.eq_ignore_ascii_case("content-length")
                    .then(|| v.trim().parse().ok())
                    .flatten()
            })
            .unwrap_or(0);

        while buf.len() < head_end + len {
            let mut chunk = [0u8; 4096];
            match sock.read(&mut chunk).await {
                Ok(0) | Err(_) => return,
                Ok(n) => buf.extend_from_slice(&chunk[..n]),
            }
        }
        let body: Value = if len == 0 {
            Value::Null
        } else {
            serde_json::from_slice(&buf[head_end..head_end + len]).unwrap_or(Value::Null)
        };
        buf.drain(..head_end + len);

        let (status, out) = handle(&state, &method, &path, body).await;
        let payload = serde_json::to_vec(&out).expect("a Value serialises");
        let head = format!(
            "HTTP/1.1 {status} {}\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n",
            reason(status),
            payload.len()
        );
        if sock.write_all(head.as_bytes()).await.is_err() || sock.write_all(&payload).await.is_err()
        {
            return;
        }
    }
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        400 => "Bad Request",
        404 => "Not Found",
        _ => "Unknown",
    }
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

// ---------------------------------------------------------------------------
// Routes
// ---------------------------------------------------------------------------

async fn handle(state: &Arc<Mutex<State>>, method: &str, path: &str, body: Value) -> (u16, Value) {
    {
        let mut st = state.lock().await;
        st.stats.requests += 1;
    }
    let segs: Vec<&str> = path.trim_matches('/').split('/').collect();
    match (method, segs.as_slice()) {
        ("POST", ["v1", "search"]) => search(state).await,
        ("POST", ["v1", "databases"]) => create_database(state, body).await,
        ("GET", ["v1", "data_sources", id]) => get_data_source(state, id).await,
        ("PATCH", ["v1", "data_sources", id]) => patch_data_source(state, id, body).await,
        ("POST", ["v1", "data_sources", id, "query"]) => query(state, id, body).await,
        ("POST", ["v1", "pages"]) => create_page(state, body).await,
        ("PATCH", ["v1", "pages", id]) => patch_page(state, id, body).await,
        _ => (
            404,
            json!({ "object": "error", "status": 404, "code": "not_found",
                    "message": format!("the mock has no route for {method} {path}") }),
        ),
    }
}

async fn search(state: &Arc<Mutex<State>>) -> (u16, Value) {
    let st = state.lock().await;
    let results: Vec<Value> = st
        .dbs
        .iter()
        .map(|d| {
            json!({
                "object": "data_source",
                "id": d.data_source_id,
                "title": [{ "type": "text", "plain_text": d.title }],
                "database_parent": { "type": "page_id", "page_id": d.parent_page_id },
                "in_trash": false,
            })
        })
        .collect();
    (
        200,
        json!({ "object": "list", "results": results, "has_more": false }),
    )
}

async fn create_database(state: &Arc<Mutex<State>>, body: Value) -> (u16, Value) {
    let mut st = state.lock().await;
    st.stats.schema_writes += 1;
    let parent = body
        .pointer("/parent/page_id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let title = body
        .pointer("/title/0/text/content")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let Some(props) = body
        .pointer("/initial_data_source/properties")
        .and_then(Value::as_object)
        .cloned()
    else {
        return bad("create database without initial_data_source.properties");
    };

    let database_id = st.next_id("db");
    let data_source_id = st.next_id("ds");
    let mut built = Vec::new();
    for (name, schema) in props {
        let kind = schema
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("rich_text")
            .to_string();
        let id = st.next_id("pid");
        built.push(Prop { id, name, kind });
    }
    st.dbs.push(Db {
        database_id: database_id.clone(),
        data_source_id: data_source_id.clone(),
        parent_page_id: parent,
        title,
        props: built,
    });
    (
        200,
        json!({
            "object": "database",
            "id": database_id,
            "data_sources": [{ "id": data_source_id }],
        }),
    )
}

async fn get_data_source(state: &Arc<Mutex<State>>, id: &str) -> (u16, Value) {
    let st = state.lock().await;
    match st.db(id) {
        Some(db) => (200, data_source_json(db)),
        None => not_found(id),
    }
}

async fn patch_data_source(state: &Arc<Mutex<State>>, id: &str, body: Value) -> (u16, Value) {
    let mut st = state.lock().await;
    st.stats.schema_writes += 1;
    let Some(patch) = body.get("properties").and_then(Value::as_object).cloned() else {
        return bad("patch data source without properties");
    };
    let mut new_ids = Vec::new();
    {
        let Some(db) = st.dbs.iter_mut().find(|d| d.data_source_id == id) else {
            return not_found(id);
        };
        for (key, schema) in patch {
            let kind = schema
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or("rich_text")
                .to_string();
            // "The keys are property names or IDs." An id that is already
            // there is a conversion; anything else makes a new column.
            match db.props.iter_mut().find(|p| p.id == key) {
                Some(p) => p.kind = kind,
                None => new_ids.push((key, kind)),
            }
        }
    }
    for (name, kind) in new_ids {
        let id_new = st.next_id("pid");
        let db = st
            .dbs
            .iter_mut()
            .find(|d| d.data_source_id == id)
            .expect("checked above");
        db.props.push(Prop {
            id: id_new,
            name,
            kind,
        });
    }
    let db = st.db(id).expect("checked above");
    (200, data_source_json(db))
}

fn data_source_json(db: &Db) -> Value {
    let mut props = Map::new();
    for p in &db.props {
        let mut o = Map::new();
        o.insert("id".into(), json!(p.id));
        o.insert("name".into(), json!(p.name));
        o.insert("type".into(), json!(p.kind));
        o.insert(p.kind.clone(), json!({}));
        props.insert(p.name.clone(), Value::Object(o));
    }
    json!({
        "object": "data_source",
        "id": db.data_source_id,
        "in_trash": false,
        "properties": props,
    })
}

/// Read now, answer late -- which is what a slow API is.
///
/// The order matters and it is the whole of invariant 6. Sleeping *before*
/// reading would make a slow answer reflect the state at the moment it was
/// sent, and two callers would then see each other's writes; that is not a
/// slow API, it is a fast one behind a queue. Answering from the state as it
/// was when the request arrived is what opens the check-then-act window, and
/// the window is the thing under test.
async fn query(state: &Arc<Mutex<State>>, id: &str, body: Value) -> (u16, Value) {
    let (delay, answer) = {
        let mut st = state.lock().await;
        (st.query_delay, query_now(&mut st, id, &body))
    };
    if !delay.is_zero() {
        tokio::time::sleep(delay).await;
    }
    answer
}

fn query_now(st: &mut State, id: &str, body: &Value) -> (u16, Value) {
    st.stats.queries += 1;
    let Some(db) = st.db(id).cloned() else {
        return not_found(id);
    };

    let filter = body.get("filter");
    let mut matching: Vec<&Page> = Vec::new();
    for p in st
        .pages
        .iter()
        .filter(|p| p.data_source_id == id && !p.in_trash)
    {
        match matches(p, filter) {
            Ok(true) => matching.push(p),
            Ok(false) => {}
            Err(why) => return bad(&why),
        }
    }

    if body.pointer("/sorts/0/timestamp").and_then(Value::as_str) == Some("last_edited_time") {
        let descending =
            body.pointer("/sorts/0/direction").and_then(Value::as_str) == Some("descending");
        matching.sort_by_key(|p| p.last_edited);
        if descending {
            matching.reverse();
        }
    }

    // Paged like the real thing, with an opaque cursor, so a client that
    // ignored `has_more` could not look correct.
    let page_size = body
        .get("page_size")
        .and_then(Value::as_u64)
        .unwrap_or(100)
        .clamp(1, 100) as usize;
    let start: usize = body
        .get("start_cursor")
        .and_then(Value::as_str)
        .and_then(|c| c.parse().ok())
        .unwrap_or(0);
    let total = matching.len();
    let end = (start + page_size).min(total);
    let results: Vec<Value> = matching[start.min(total)..end]
        .iter()
        .map(|p| page_json(&db, p))
        .collect();
    let has_more = end < total;
    (
        200,
        json!({
            "object": "list",
            "results": results,
            "has_more": has_more,
            "next_cursor": if has_more { json!(end.to_string()) } else { Value::Null },
        }),
    )
}

/// The two filters the bridge sends, and nothing else.
///
/// An unrecognised filter is a 400 rather than "everything matches". The
/// permissive version is how a mock makes `find_by_uid` answer yes for every
/// UID, which turns every create into an adopt and hides the bug under test.
fn matches(p: &Page, filter: Option<&Value>) -> Result<bool, String> {
    let Some(f) = filter else { return Ok(true) };

    if let Some(prop_id) = f.get("property").and_then(Value::as_str) {
        let Some(want) = f.pointer("/rich_text/equals").and_then(Value::as_str) else {
            return Err(format!("the mock only knows rich_text.equals: {f}"));
        };
        let have = plain(p.values.get(prop_id).and_then(|v| v.get("rich_text")));
        return Ok(have == want);
    }

    if f.get("timestamp").and_then(Value::as_str) == Some("last_edited_time") {
        let Some(after) = f.pointer("/last_edited_time/after").and_then(Value::as_str) else {
            return Err(format!("the mock only knows last_edited_time.after: {f}"));
        };
        let after = DateTime::parse_from_rfc3339(after)
            .map_err(|e| format!("after is not RFC 3339: {after:?}: {e}"))?
            .with_timezone(&Utc);
        // Exclusive, deliberately. See the module header.
        return Ok(p.last_edited > after);
    }

    Err(format!("the mock has no rule for this filter: {f}"))
}

async fn create_page(state: &Arc<Mutex<State>>, body: Value) -> (u16, Value) {
    let mut st = state.lock().await;
    st.stats.creates += 1;
    let Some(ds) = body
        .pointer("/parent/data_source_id")
        .and_then(Value::as_str)
        .map(str::to_string)
    else {
        return bad("create page without parent.data_source_id");
    };
    if st.db(&ds).is_none() {
        return not_found(&ds);
    }
    let values = body
        .get("properties")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let id = st.next_id("page");
    let page = Page {
        id: id.clone(),
        data_source_id: ds.clone(),
        values,
        last_edited: Utc::now(),
        in_trash: false,
    };
    st.pages.push(page.clone());
    let db = st.db(&ds).expect("checked above");
    (200, page_json(db, &page))
}

async fn patch_page(state: &Arc<Mutex<State>>, id: &str, body: Value) -> (u16, Value) {
    let mut st = state.lock().await;
    st.stats.updates += 1;
    let Some(idx) = st.pages.iter().position(|p| p.id == id) else {
        return not_found(id);
    };
    let ds = st.pages[idx].data_source_id.clone();
    {
        let page = &mut st.pages[idx];
        if let Some(trash) = body.get("in_trash").and_then(Value::as_bool) {
            page.in_trash = trash;
        }
        if let Some(props) = body.get("properties").and_then(Value::as_object) {
            for (k, v) in props {
                page.values.insert(k.clone(), v.clone());
            }
        }
        // A write moves `last_edited_time`. That is not incidental: it is why
        // the Notion direction sees its own echo, and the guard against it is
        // what invariant 1 is about.
        page.last_edited = Utc::now();
    }
    let page = st.pages[idx].clone();
    let db = st.db(&ds).expect("a page always has its data source");
    (200, page_json(db, &page))
}

/// The `properties` map comes back keyed by **name**, with the id inside each
/// value -- which is what the real API does, and what forces the bridge's
/// reader to walk the values looking at `id` instead of indexing by name.
fn page_json(db: &Db, p: &Page) -> Value {
    let mut props = Map::new();
    for prop in &db.props {
        let stored = p
            .values
            .get(&prop.id)
            .cloned()
            .unwrap_or_else(|| match prop.kind.as_str() {
                "date" => json!({ "date": Value::Null }),
                other => json!({ other: [] }),
            });
        let mut o = stored.as_object().cloned().unwrap_or_default();
        o.insert("id".into(), json!(prop.id));
        o.insert("type".into(), json!(prop.kind));
        props.insert(prop.name.clone(), Value::Object(o));
    }
    json!({
        "object": "page",
        "id": p.id,
        "in_trash": p.in_trash,
        "last_edited_time": stamp_ms(p.last_edited),
        "properties": props,
    })
}

// ---------------------------------------------------------------------------
// Small change
// ---------------------------------------------------------------------------

fn bad(message: &str) -> (u16, Value) {
    (
        400,
        json!({ "object": "error", "status": 400, "code": "validation_error", "message": message }),
    )
}

fn not_found(id: &str) -> (u16, Value) {
    (
        404,
        json!({ "object": "error", "status": 404, "code": "object_not_found",
                "message": format!("Could not find object with ID: {id}") }),
    )
}

fn rich(s: &str) -> Value {
    json!([{ "type": "text", "text": { "content": s }, "plain_text": s }])
}

pub fn plain(v: Option<&Value>) -> String {
    let Some(Value::Array(items)) = v else {
        return String::new();
    };
    items
        .iter()
        .map(|i| {
            i.get("plain_text")
                .and_then(Value::as_str)
                .or_else(|| i.pointer("/text/content").and_then(Value::as_str))
                .unwrap_or("")
        })
        .collect()
}

fn stamp(t: DateTime<Utc>) -> String {
    t.to_rfc3339_opts(SecondsFormat::Secs, true)
}

fn stamp_ms(t: DateTime<Utc>) -> String {
    t.to_rfc3339_opts(SecondsFormat::Millis, true)
}
