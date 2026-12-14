//! The Notion side of the bridge, against the `2025-09-03` API.
//!
//! That version split databases from data sources, and the split is the whole
//! shape of this file. A database is created once, at
//! `POST /v1/databases`, and everything afterwards -- the schema, the queries,
//! the parent of a new page -- addresses the *data source* inside it. From the
//! upgrade guide: "Properties for the initial data source you're creating now
//! go under `initial_data_source[properties]` to better separate data source
//! specific properties vs. ones that apply to the entire database."
//!
//! The other load-bearing fact is from the property object reference: "A
//! property's `id` stays the same when its name changes." Every column here is
//! therefore addressed by id and never by name, so a user renaming `Notes` to
//! `Scratch` does not make the bridge create a second `Notes`. The one place a
//! name is used is a cold start, when no id is known yet -- and the moment one
//! is known the name stops being consulted.
//!
//! Nothing in this file is allowed to run against a real workspace during
//! development; see CLAUDE.md. The tests at the bottom drive it with
//! constructed responses through the [`Http`] seam.

use async_trait::async_trait;
use chrono::{DateTime, NaiveDate, SecondsFormat, TimeZone, Utc};
use serde_json::{json, Map, Value};

use crate::ports::{Error, Notion, Result};
use crate::types::{EventFields, NotionTarget};

/// The version this module is written against. Databases and data sources are
/// separate from here on; sending an older version changes the meaning of
/// nearly every request below.
pub const NOTION_VERSION: &str = "2025-09-03";

pub const API_BASE: &str = "https://api.notion.com";

/// The database the bridge creates and then recognises again. It is matched by
/// title only on a cold start -- once a data source id is known, that is what
/// is used.
pub const TARGET_TITLE: &str = "notion-bridge calendar";

/// Notion rejects a single rich text object longer than this, so a long
/// `DESCRIPTION` is split across several rather than being lost to a 400.
const RICH_TEXT_LIMIT: usize = 2000;

// ---------------------------------------------------------------------------
// The HTTP seam
// ---------------------------------------------------------------------------

/// Why a trait and not a base URL pointed at a local server: the interesting
/// assertions in this module are about the *request body* -- that a filter is
/// keyed on a property id rather than a name, that an all-day date serialises
/// without a time, that reconciliation sends exactly one property back. A
/// trait hands the test the request as a `Value` to assert on directly. A real
/// socket would make the same tests go through ports, timeouts and a second
/// serialisation round-trip to learn less.
///
/// The real implementation ([`ReqwestHttp`]) still takes a base URL, so
/// pointing it at a local server stays possible for an end-to-end test later.
#[async_trait]
pub trait Http: Send + Sync {
    async fn send(&self, req: Request) -> Result<Response>;
}

#[async_trait]
impl<T: Http + ?Sized> Http for std::sync::Arc<T> {
    async fn send(&self, req: Request) -> Result<Response> {
        (**self).send(req).await
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Method {
    Get,
    Post,
    Patch,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Request {
    pub method: Method,
    /// Path only, e.g. `/v1/data_sources/abc/query`. The host belongs to the
    /// transport.
    pub path: String,
    pub body: Option<Value>,
}

impl Request {
    pub fn get(path: impl Into<String>) -> Self {
        Request {
            method: Method::Get,
            path: path.into(),
            body: None,
        }
    }
    pub fn post(path: impl Into<String>, body: Value) -> Self {
        Request {
            method: Method::Post,
            path: path.into(),
            body: Some(body),
        }
    }
    pub fn patch(path: impl Into<String>, body: Value) -> Self {
        Request {
            method: Method::Patch,
            path: path.into(),
            body: Some(body),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Response {
    pub status: u16,
    /// `Value::Null` for an empty body.
    pub body: Value,
}

/// The real transport.
pub struct ReqwestHttp {
    client: reqwest::Client,
    base: String,
}

impl ReqwestHttp {
    pub fn new(token: &str) -> Result<Self> {
        Self::with_base(token, API_BASE)
    }

    pub fn with_base(token: &str, base: &str) -> Result<Self> {
        let client = reqwest::Client::builder()
            .default_headers(default_headers(token)?)
            .build()
            .map_err(|e| Error::Transport(e.to_string()))?;
        Ok(ReqwestHttp {
            client,
            base: base.trim_end_matches('/').to_string(),
        })
    }

    /// The token is an integration secret and belongs in the environment, not
    /// in a config file that gets committed.
    pub fn from_env() -> Result<Self> {
        let token = std::env::var("NOTION_TOKEN")
            .map_err(|_| Error::Transport("NOTION_TOKEN is not set".into()))?;
        Self::new(&token)
    }
}

pub fn default_headers(token: &str) -> Result<reqwest::header::HeaderMap> {
    use reqwest::header::{HeaderMap, HeaderValue, AUTHORIZATION, CONTENT_TYPE};
    let mut h = HeaderMap::new();
    let mut auth = HeaderValue::from_str(&format!("Bearer {token}"))
        .map_err(|_| Error::Transport("NOTION_TOKEN is not a valid header value".into()))?;
    auth.set_sensitive(true);
    h.insert(AUTHORIZATION, auth);
    h.insert("Notion-Version", HeaderValue::from_static(NOTION_VERSION));
    h.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    Ok(h)
}

/// A request's operation name, for metrics.
///
/// Derived from the method and the *shape* of the path, never from the path
/// itself: `/v1/data_sources/<id>/query` and `/v1/pages/<id>` both carry
/// identifiers, and an identifier in a metric label is an unbounded series
/// count and, for a page id, a pointer at somebody's data.
///
/// `update_page` and `archive_page` are both `PATCH /v1/pages/{id}` and are
/// deliberately not split here. Telling them apart means reading the body for
/// `in_trash`, and a transport-level counter that inspects bodies to label
/// itself is the kind of thing that later gets a calendar summary into a
/// label by accident. The two are distinguishable in the trace instead, where
/// the span carries the call that made them.
pub(crate) fn operation_of(method: Method, path: &str) -> &'static str {
    let segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    match (method, segments.as_slice()) {
        (Method::Post, ["v1", "databases"]) => "create_database",
        (Method::Post, ["v1", "search"]) => "search",
        (Method::Post, ["v1", "pages"]) => "create_page",
        (Method::Patch, ["v1", "pages", _]) => "patch_page",
        (Method::Get, ["v1", "data_sources", _]) => "fetch_schema",
        (Method::Patch, ["v1", "data_sources", _]) => "update_schema",
        (Method::Post, ["v1", "data_sources", _, "query"]) => "query",
        _ => "other",
    }
}

#[async_trait]
impl Http for ReqwestHttp {
    async fn send(&self, req: Request) -> Result<Response> {
        let url = format!("{}{}", self.base, req.path);
        // Measured here, in the real transport, and not in `NotionClient`.
        // A single logical operation can be several requests -- `ensure_target`
        // is up to three, `changed_since` is one per page of results -- and
        // the question this answers is about the rate limit, which counts
        // requests. Counting operations would have said 1 where Notion saw 14.
        let operation = operation_of(req.method, &req.path);
        let started = std::time::Instant::now();
        let mut rb = match req.method {
            Method::Get => self.client.get(url),
            Method::Post => self.client.post(url),
            Method::Patch => self.client.patch(url),
        };
        if let Some(body) = &req.body {
            rb = rb.json(body);
        }
        let resp = rb.send().await.map_err(|e| {
            // A transport failure never reached Notion and has no status, but
            // it is still a request that was attempted and still counts
            // against a retry budget. Dropping it would make the counter
            // disagree with reality exactly when things are going wrong.
            crate::metrics::notion_request(
                operation,
                "transport_error",
                started.elapsed().as_secs_f64(),
            );
            Error::Transport(e.to_string())
        })?;
        let status = resp.status().as_u16();
        crate::metrics::notion_request(
            operation,
            crate::metrics::status_class(status),
            started.elapsed().as_secs_f64(),
        );
        let text = resp
            .text()
            .await
            .map_err(|e| Error::Transport(e.to_string()))?;
        let body = if text.trim().is_empty() {
            Value::Null
        } else {
            serde_json::from_str(&text)
                .map_err(|e| Error::Protocol(format!("HTTP {status}: body is not JSON: {e}")))?
        };
        Ok(Response { status, body })
    }
}

// ---------------------------------------------------------------------------
// The template
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Title,
    Date,
    RichText,
}

impl Kind {
    fn as_str(self) -> &'static str {
        match self {
            Kind::Title => "title",
            Kind::Date => "date",
            Kind::RichText => "rich_text",
        }
    }
}

struct Slot {
    name: &'static str,
    kind: Kind,
}

/// The five columns, in the order they appear in [`NotionTarget`].
const SLOTS: [Slot; 5] = [
    Slot {
        name: "Name",
        kind: Kind::Title,
    },
    Slot {
        name: "Date",
        kind: Kind::Date,
    },
    Slot {
        name: "Notes",
        kind: Kind::RichText,
    },
    Slot {
        name: "Location",
        kind: Kind::RichText,
    },
    Slot {
        name: "CalDAV UID",
        kind: Kind::RichText,
    },
];

/// A property *schema* object: `{"type": "rich_text", "rich_text": {}}`.
fn schema_of(kind: Kind) -> Value {
    let mut m = Map::new();
    m.insert("type".into(), Value::String(kind.as_str().into()));
    m.insert(kind.as_str().into(), Value::Object(Map::new()));
    Value::Object(m)
}

/// What a slot resolved to against a live schema.
#[derive(Debug, PartialEq, Eq)]
enum Found {
    /// Present and the right type. The id is kept whatever the column is
    /// called now.
    Id(String),
    /// Present under the stored id but converted to another type. Re-asserted
    /// by id -- never by name, and without touching the user's rename.
    Convert(String),
    /// Deleted, or never there. Added back under the template name.
    Missing,
}

// ---------------------------------------------------------------------------
// The client
// ---------------------------------------------------------------------------

pub struct NotionClient<H> {
    http: H,
    /// What the store remembers about the target from the last run.
    ///
    /// Reconciliation cannot be done without it: a renamed column is only
    /// recognisable by the id that survived the rename, and `ensure_target`
    /// takes nothing but a parent page. So the caller loads
    /// [`crate::ports::Store::target`] and hands it over here. `None` is a
    /// cold start, and a cold start is the only time a name is matched.
    known: Option<NotionTarget>,
}

impl NotionClient<ReqwestHttp> {
    pub fn from_env(known: Option<NotionTarget>) -> Result<Self> {
        Ok(NotionClient {
            http: ReqwestHttp::from_env()?,
            known,
        })
    }

    /// A client for one link's token.
    ///
    /// `from_env` above reads a single process-wide `NOTION_TOKEN`, which is
    /// the thing that made this bridge serve exactly one workspace. Once
    /// tokens arrive per link -- one OAuth grant per account -- the token has
    /// to be an argument.
    pub fn with_token(token: &str, known: Option<NotionTarget>) -> Result<Self> {
        Ok(NotionClient {
            http: ReqwestHttp::new(token)?,
            known,
        })
    }
}

impl<H: Http> NotionClient<H> {
    pub fn with_http(http: H, known: Option<NotionTarget>) -> Self {
        NotionClient { http, known }
    }

    async fn json(&self, req: Request) -> Result<Value> {
        let resp = self.http.send(req).await?;
        if (200..300).contains(&resp.status) {
            Ok(resp.body)
        } else {
            Err(api_error(resp.status, &resp.body))
        }
    }

    /// `Ok(None)` for a 404: "the thing is not there" is an answer here, not a
    /// failure -- it is how a deleted database is noticed.
    async fn json_opt(&self, req: Request) -> Result<Option<Value>> {
        let resp = self.http.send(req).await?;
        match resp.status {
            200..=299 => Ok(Some(resp.body)),
            404 => Ok(None),
            _ => Err(api_error(resp.status, &resp.body)),
        }
    }

    /// `GET /v1/data_sources/{id}`, returning its property schema.
    /// The first data source of a database.
    ///
    /// Databases gained data sources in API version 2025-09-03, and a
    /// duplicated database has exactly one. Taking the first is correct here
    /// and would not be for a database somebody had added sources to by hand
    /// -- which the template cannot have, being a copy of ours.
    async fn first_data_source(&self, database_id: &str) -> Result<String> {
        let v = self
            .json(Request::get(format!("/v1/databases/{database_id}")))
            .await?;
        v.pointer("/data_sources/0/id")
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| {
                Error::Protocol(format!("database {database_id}: no data_sources[0].id"))
            })
    }

    async fn fetch_schema(&self, ds_id: &str) -> Result<Option<Map<String, Value>>> {
        let Some(v) = self
            .json_opt(Request::get(format!("/v1/data_sources/{ds_id}")))
            .await?
        else {
            return Ok(None);
        };
        if v.get("in_trash").and_then(Value::as_bool).unwrap_or(false) {
            // Trashed is as good as absent: writes to it would succeed and be
            // invisible.
            return Ok(None);
        }
        Ok(Some(properties_of(&v)?))
    }

    /// Cold start only: find the data source by title under the parent page.
    /// `/v1/search` takes `{"property": "object", "value": "data_source"}` and
    /// a data source result carries `database_parent`, which is the page the
    /// database sits on.
    async fn search_target(&self, parent_page_id: &str) -> Result<Option<String>> {
        let body = json!({
            "query": TARGET_TITLE,
            "filter": { "property": "object", "value": "data_source" },
            "page_size": 100,
        });
        let v = self.json(Request::post("/v1/search", body)).await?;
        let results = v
            .get("results")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        for r in results {
            if plain_text(r.get("title")) != TARGET_TITLE {
                continue;
            }
            let under = r
                .pointer("/database_parent/page_id")
                .and_then(Value::as_str);
            if under.is_none_or(|p| !same_id(p, parent_page_id)) {
                continue;
            }
            if r.get("in_trash").and_then(Value::as_bool).unwrap_or(false) {
                continue;
            }
            let id = r
                .get("id")
                .and_then(Value::as_str)
                .ok_or_else(|| Error::Protocol("search result has no id".into()))?;
            return Ok(Some(id.to_string()));
        }
        Ok(None)
    }

    async fn create_target(&self, parent_page_id: &str) -> Result<NotionTarget> {
        let mut schema = Map::new();
        for slot in &SLOTS {
            schema.insert(slot.name.to_string(), schema_of(slot.kind));
        }
        let body = json!({
            "parent": { "type": "page_id", "page_id": parent_page_id },
            "title": [{ "type": "text", "text": { "content": TARGET_TITLE } }],
            "initial_data_source": { "properties": Value::Object(schema) },
        });
        let v = self.json(Request::post("/v1/databases", body)).await?;
        // "The `data_sources` array contains the initial data source with its
        // unique ID" -- but not its property ids, so they are read back.
        let ds_id = v
            .pointer("/data_sources/0/id")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                Error::Protocol("create database: no data_sources[0].id in response".into())
            })?
            .to_string();
        let props = self
            .fetch_schema(&ds_id)
            .await?
            .ok_or_else(|| Error::Protocol(format!("data source {ds_id} vanished after create")))?;
        let resolved: Vec<Option<String>> = SLOTS
            .iter()
            .map(|s| find_by_name(&props, s.name, s.kind))
            .collect();
        assemble(&ds_id, &resolved)
    }

    /// Put back what is missing, re-assert what was converted, leave
    /// everything else -- including columns the user added -- alone.
    async fn reconcile(&self, ds_id: &str, props: Map<String, Value>) -> Result<NotionTarget> {
        // The stored ids only mean anything for the data source they came
        // from. If the store is pointing somewhere else, this is a cold start.
        let known = self.known.as_ref().filter(|t| t.data_source_id == ds_id);
        let mut resolved: Vec<Option<String>> = vec![None; SLOTS.len()];
        let mut patch = Map::new();
        for (i, slot) in SLOTS.iter().enumerate() {
            let known_id = known.map(|t| stored_id(t, i));
            match find_slot(&props, slot, known_id) {
                Found::Id(id) => resolved[i] = Some(id),
                Found::Convert(id) => {
                    // The key is the id, so the user's rename survives.
                    patch.insert(id.clone(), schema_of(slot.kind));
                    resolved[i] = Some(id);
                }
                Found::Missing => {
                    tracing::info!(column = slot.name, "property is gone; adding it back");
                    patch.insert(slot.name.to_string(), schema_of(slot.kind));
                }
            }
        }
        if patch.is_empty() {
            return assemble(ds_id, &resolved);
        }
        // "The keys are property names or IDs, and the values are property
        // configuration objects." A key that matches nothing creates a new
        // property; only the keys in this map are touched.
        let v = self
            .json(Request::patch(
                format!("/v1/data_sources/{ds_id}"),
                json!({ "properties": Value::Object(patch) }),
            ))
            .await?;
        let props = properties_of(&v)?;
        for (i, slot) in SLOTS.iter().enumerate() {
            if resolved[i].is_none() {
                // Just created under the template name, so this is the one
                // moment the name is the only handle there is.
                resolved[i] = find_by_name(&props, slot.name, slot.kind);
            }
        }
        assemble(ds_id, &resolved)
    }

    fn query_path(&self, target: &NotionTarget) -> String {
        format!("/v1/data_sources/{}/query", target.data_source_id)
    }
}

#[async_trait]
impl<H: Http> Notion for NotionClient<H> {
    async fn ensure_target(
        &self,
        parent_page_id: &str,
        database_id: Option<&str>,
    ) -> Result<NotionTarget> {
        // 0. A database the portal already knows about, by id.
        //
        // Ahead of the remembered data source on purpose: the link is the
        // authority on which database this calendar belongs to, and a stale
        // `known` from an earlier binding would otherwise win.
        if let Some(db_id) = database_id {
            let ds_id = self.first_data_source(db_id).await?;
            if let Some(props) = self.fetch_schema(&ds_id).await? {
                return self.reconcile(&ds_id, props).await;
            }
            return Err(Error::Protocol(format!(
                "database {db_id} has no readable data source"
            )));
        }
        // 1. The id the store remembers, if there is one.
        if let Some(known) = &self.known {
            if let Some(props) = self.fetch_schema(&known.data_source_id).await? {
                return self.reconcile(&known.data_source_id.clone(), props).await;
            }
            tracing::warn!(
                data_source = %known.data_source_id,
                "stored data source is gone; looking for it by title"
            );
        }
        // 2. Otherwise by title, under the parent page.
        if let Some(ds_id) = self.search_target(parent_page_id).await? {
            if let Some(props) = self.fetch_schema(&ds_id).await? {
                return self.reconcile(&ds_id, props).await;
            }
        }
        // 3. Absent. Create it.
        self.create_target(parent_page_id).await
    }

    async fn find_by_uid(&self, target: &NotionTarget, uid: &str) -> Result<Option<String>> {
        // Keyed on the property *id*: "The name of the property as it appears
        // in the database, or the property ID". A name here would stop working
        // the first time somebody renamed the column, and the failure would
        // look like "the UID is not there", i.e. a duplicate page.
        //
        // Archived pages are deliberately not searched. A revival is
        // recognised from the store, which holds the page id for an archived
        // link; letting a trashed page answer here would have the bridge write
        // into the trash.
        let body = json!({
            "filter": { "property": target.prop_uid, "rich_text": { "equals": uid } },
            "page_size": 1,
        });
        let v = self
            .json(Request::post(self.query_path(target), body))
            .await?;
        Ok(v.pointer("/results/0/id")
            .and_then(Value::as_str)
            .map(str::to_string))
    }

    async fn create_page(&self, target: &NotionTarget, fields: &EventFields) -> Result<String> {
        // 2025-09-03: a page's parent is a data source, not a database.
        let body = json!({
            "parent": { "type": "data_source_id", "data_source_id": target.data_source_id },
            "properties": property_values(target, fields),
        });
        let v = self.json(Request::post("/v1/pages", body)).await?;
        v.get("id")
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| Error::Protocol("create page: no id in response".into()))
    }

    async fn update_page(
        &self,
        target: &NotionTarget,
        page_id: &str,
        fields: &EventFields,
    ) -> Result<()> {
        let body = json!({ "properties": property_values(target, fields) });
        self.json(Request::patch(format!("/v1/pages/{page_id}"), body))
            .await?;
        Ok(())
    }

    async fn archive_page(&self, page_id: &str) -> Result<()> {
        // `in_trash`, not a delete: "Whether the page has been trashed. Use
        // this field ... as a body parameter in Update page to trash or
        // restore a page." Reversible, which a delete is not.
        let body = json!({ "in_trash": true });
        self.json(Request::patch(format!("/v1/pages/{page_id}"), body))
            .await?;
        Ok(())
    }

    async fn changed_since(
        &self,
        target: &NotionTarget,
        since: Option<DateTime<Utc>>,
    ) -> Result<Vec<(String, EventFields, DateTime<Utc>)>> {
        let mut out = Vec::new();
        let mut cursor: Option<String> = None;
        loop {
            let mut body = Map::new();
            if let Some(ts) = since {
                body.insert(
                    "filter".into(),
                    json!({
                        "timestamp": "last_edited_time",
                        "last_edited_time": { "after": ts.to_rfc3339_opts(SecondsFormat::Secs, true) },
                    }),
                );
            }
            body.insert(
                "sorts".into(),
                json!([{ "timestamp": "last_edited_time", "direction": "ascending" }]),
            );
            body.insert("page_size".into(), json!(100));
            if let Some(c) = &cursor {
                body.insert("start_cursor".into(), json!(c));
            }
            let v = self
                .json(Request::post(self.query_path(target), Value::Object(body)))
                .await?;
            let results = v
                .get("results")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            for page in results {
                let Some(id) = page.get("id").and_then(Value::as_str) else {
                    return Err(Error::Protocol("query result has no page id".into()));
                };
                let edited = page
                    .get("last_edited_time")
                    .and_then(Value::as_str)
                    .ok_or_else(|| Error::Protocol(format!("page {id} has no last_edited_time")))?;
                let edited = parse_stamp(edited)?;
                match fields_from_page(target, page)? {
                    Some(fields) => out.push((id.to_string(), fields, edited)),
                    // A row somebody typed into the database by hand, with no
                    // date. There is no event in it to send anywhere.
                    None => tracing::debug!(page = id, "skipping row with no date"),
                }
            }
            let has_more = v.get("has_more").and_then(Value::as_bool).unwrap_or(false);
            let next = v
                .get("next_cursor")
                .and_then(Value::as_str)
                .map(str::to_string);
            match (has_more, next) {
                (true, Some(c)) => cursor = Some(c),
                // `has_more` without a cursor would otherwise loop forever.
                _ => break,
            }
        }
        Ok(out)
    }
}

// ---------------------------------------------------------------------------
// Schema matching
// ---------------------------------------------------------------------------

fn stored_id(t: &NotionTarget, slot: usize) -> &str {
    match slot {
        0 => &t.prop_title,
        1 => &t.prop_date,
        2 => &t.prop_notes,
        3 => &t.prop_location,
        _ => &t.prop_uid,
    }
}

fn properties_of(ds: &Value) -> Result<Map<String, Value>> {
    ds.get("properties")
        .and_then(Value::as_object)
        .cloned()
        .ok_or_else(|| Error::Protocol("data source has no properties map".into()))
}

fn prop_id(p: &Value) -> Option<String> {
    p.get("id").and_then(Value::as_str).map(str::to_string)
}

fn prop_type(p: &Value) -> Option<&str> {
    p.get("type").and_then(Value::as_str)
}

fn find_by_id<'a>(props: &'a Map<String, Value>, id: &str) -> Option<&'a Value> {
    props
        .values()
        .find(|p| p.get("id").and_then(Value::as_str) == Some(id))
}

fn find_by_name(props: &Map<String, Value>, name: &str, kind: Kind) -> Option<String> {
    props
        .values()
        .find(|p| {
            p.get("name").and_then(Value::as_str) == Some(name)
                && prop_type(p) == Some(kind.as_str())
        })
        .and_then(prop_id)
}

/// The rule that matters: when an id is known it is the *only* thing consulted.
///
/// Falling back to the name when the id is gone would adopt whatever column
/// happens to be called `Notes` today -- somebody else's column, with somebody
/// else's content, which the bridge would then start overwriting. A deleted
/// column is simply deleted, and gets made again.
fn find_slot(props: &Map<String, Value>, slot: &Slot, known_id: Option<&str>) -> Found {
    if slot.kind == Kind::Title {
        // "The Name property (`title`) cannot be removed or converted." There
        // is exactly one, so its type identifies it without any name matching.
        if let Some(id) = known_id {
            if let Some(p) = find_by_id(props, id) {
                if prop_type(p) == Some("title") {
                    return Found::Id(id.to_string());
                }
            }
        }
        return match props
            .values()
            .find(|p| prop_type(p) == Some("title"))
            .and_then(prop_id)
        {
            Some(id) => Found::Id(id),
            None => Found::Missing,
        };
    }
    if let Some(id) = known_id {
        return match find_by_id(props, id) {
            Some(p) if prop_type(p) == Some(slot.kind.as_str()) => Found::Id(id.to_string()),
            Some(_) => Found::Convert(id.to_string()),
            None => Found::Missing,
        };
    }
    // Cold start. No id exists yet, so the name is all there is.
    match find_by_name(props, slot.name, slot.kind) {
        Some(id) => Found::Id(id),
        None => Found::Missing,
    }
}

fn assemble(ds_id: &str, resolved: &[Option<String>]) -> Result<NotionTarget> {
    let mut ids = Vec::with_capacity(SLOTS.len());
    for (i, slot) in SLOTS.iter().enumerate() {
        match resolved.get(i).and_then(Option::as_ref) {
            Some(id) => ids.push(id.clone()),
            None => {
                return Err(Error::Protocol(format!(
                    "property '{}' is still missing after reconciling {ds_id}",
                    slot.name
                )))
            }
        }
    }
    Ok(NotionTarget {
        data_source_id: ds_id.to_string(),
        prop_title: ids[0].clone(),
        prop_date: ids[1].clone(),
        prop_notes: ids[2].clone(),
        prop_location: ids[3].clone(),
        prop_uid: ids[4].clone(),
    })
}

/// Notion hands ids back both with and without dashes depending on where they
/// came from; neither spelling is wrong.
fn same_id(a: &str, b: &str) -> bool {
    let norm = |s: &str| s.replace('-', "").to_ascii_lowercase();
    norm(a) == norm(b)
}

// ---------------------------------------------------------------------------
// Page property values
// ---------------------------------------------------------------------------

fn property_values(target: &NotionTarget, f: &EventFields) -> Value {
    // Keyed by id: "property names or IDs must match the parent data source's
    // schema".
    let mut m = Map::new();
    m.insert(
        target.prop_title.clone(),
        json!({ "title": rich_text(&f.summary) }),
    );
    m.insert(target.prop_date.clone(), json!({ "date": date_value(f) }));
    m.insert(
        target.prop_notes.clone(),
        json!({ "rich_text": rich_text(&f.description) }),
    );
    m.insert(
        target.prop_location.clone(),
        json!({ "rich_text": rich_text(&f.location) }),
    );
    m.insert(
        target.prop_uid.clone(),
        json!({ "rich_text": rich_text(&f.uid) }),
    );
    Value::Object(m)
}

fn rich_text(s: &str) -> Value {
    if s.is_empty() {
        return Value::Array(Vec::new());
    }
    let chars: Vec<char> = s.chars().collect();
    Value::Array(
        chars
            .chunks(RICH_TEXT_LIMIT)
            .map(|c| {
                let part: String = c.iter().collect();
                json!({ "type": "text", "text": { "content": part } })
            })
            .collect(),
    )
}

/// One value carries both ends: "The end of a range. `null` means a single
/// date or time."
///
/// An all-day event is a *date*, `2026-01-05` -- not `2026-01-05T00:00:00Z`.
/// Notion shows the second one as "midnight", which is a different claim about
/// the event and comes back out of the calendar as a timed event an hour wide.
fn date_value(f: &EventFields) -> Value {
    let mut m = Map::new();
    m.insert("start".into(), Value::String(stamp(f.start, f.all_day)));
    m.insert(
        "end".into(),
        match f.end {
            Some(end) => Value::String(stamp(end, f.all_day)),
            None => Value::Null,
        },
    );
    // The offset is already in the string, so no named zone is needed.
    m.insert("time_zone".into(), Value::Null);
    Value::Object(m)
}

fn stamp(t: DateTime<Utc>, all_day: bool) -> String {
    if all_day {
        t.format("%Y-%m-%d").to_string()
    } else {
        t.to_rfc3339_opts(SecondsFormat::Secs, true)
    }
}

fn parse_stamp(s: &str) -> Result<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(s)
        .map(|t| t.with_timezone(&Utc))
        .map_err(|e| Error::Protocol(format!("not an RFC 3339 timestamp: {s:?}: {e}")))
}

/// The inverse of [`stamp`]: a bare date is all-day, anything with a time is
/// not. Whether an all-day end is inclusive or exclusive is iCalendar's
/// argument, settled in `mapping`, not here.
fn parse_date_end(s: &str) -> Result<(DateTime<Utc>, bool)> {
    if s.contains('T') {
        Ok((parse_stamp(s)?, false))
    } else {
        let d = NaiveDate::parse_from_str(s, "%Y-%m-%d")
            .map_err(|e| Error::Protocol(format!("not a date: {s:?}: {e}")))?;
        let naive = d
            .and_hms_opt(0, 0, 0)
            .ok_or_else(|| Error::Protocol(format!("date {s:?} has no midnight")))?;
        Ok((Utc.from_utc_datetime(&naive), true))
    }
}

/// Reads a page back by property id. The `properties` map is keyed by *name*,
/// which is exactly why this walks the values looking at `id` instead.
fn page_prop<'a>(page: &'a Value, id: &str) -> Option<&'a Value> {
    page.get("properties")
        .and_then(Value::as_object)
        .and_then(|m| {
            m.values()
                .find(|v| v.get("id").and_then(Value::as_str) == Some(id))
        })
}

fn plain_text(v: Option<&Value>) -> String {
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

fn text_of(page: &Value, id: &str) -> String {
    match page_prop(page, id) {
        Some(p) => plain_text(p.get("title").or_else(|| p.get("rich_text"))),
        None => String::new(),
    }
}

/// `Ok(None)` for a row with no date: there is no event in it.
fn fields_from_page(target: &NotionTarget, page: &Value) -> Result<Option<EventFields>> {
    let date = page_prop(page, &target.prop_date).and_then(|p| p.get("date"));
    let Some(start_raw) = date.and_then(|d| d.get("start")).and_then(Value::as_str) else {
        return Ok(None);
    };
    let (start, all_day) = parse_date_end(start_raw)?;
    let end = match date.and_then(|d| d.get("end")).and_then(Value::as_str) {
        Some(raw) => Some(parse_date_end(raw)?.0),
        None => None,
    };
    Ok(Some(EventFields {
        uid: text_of(page, &target.prop_uid),
        summary: text_of(page, &target.prop_title),
        description: text_of(page, &target.prop_notes),
        location: text_of(page, &target.prop_location),
        start,
        end,
        all_day,
    }))
}

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

/// A Notion error body is `{"object":"error","status":…,"code":…,"message":…}`.
/// Anything that could be a different answer later -- rate limiting, a 5xx --
/// is [`Error::Transport`]; a 4xx is the bridge being wrong about something and
/// is [`Error::Protocol`]. Neither is a panic, and the code is kept because it
/// is the only part of the message worth matching on.
/// Test-visible alias. The mapping is small and entirely about which
/// failures are worth distinguishing, which is exactly the kind of thing
/// that gets flattened by a later edit if nothing asserts it.
pub fn api_error_for_test(status: u16, body: &Value) -> Error {
    api_error(status, body)
}

fn api_error(status: u16, body: &Value) -> Error {
    let code = body
        .get("code")
        .and_then(Value::as_str)
        .unwrap_or("unknown_error");
    let message = body
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("no message");
    let text = format!("notion HTTP {status} {code}: {message}");
    if status == 429 || status >= 500 {
        Error::Transport(text)
    } else if status == 401 {
        Error::Unauthorized(crate::ports::Provider::Notion, text)
    } else if code == "validation_error" {
        // Notion judged the content, not the request. Sending it again
        // produces the same answer, so this has to leave the batch rather
        // than stall it. Only `validation_error`: a 400 for a malformed
        // request is our bug and should keep failing loudly until it is
        // fixed.
        Error::Rejected(text)
    } else {
        Error::Protocol(text)
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    /// Answers requests from a closure and keeps every request it was given,
    /// so a test can assert on the body that went out.
    struct Fake {
        seen: Mutex<Vec<Request>>,
        reply: Box<dyn Fn(&Request) -> Response + Send + Sync>,
    }

    impl Fake {
        fn new(reply: impl Fn(&Request) -> Response + Send + Sync + 'static) -> Arc<Self> {
            Arc::new(Fake {
                seen: Mutex::new(Vec::new()),
                reply: Box::new(reply),
            })
        }
        fn requests(&self) -> Vec<Request> {
            self.seen.lock().unwrap().clone()
        }
        fn only(&self, method: Method, path_contains: &str) -> Request {
            let got: Vec<Request> = self
                .requests()
                .into_iter()
                .filter(|r| r.method == method && r.path.contains(path_contains))
                .collect();
            assert_eq!(
                got.len(),
                1,
                "expected exactly one {method:?} {path_contains}: {got:#?}"
            );
            got.into_iter().next().unwrap()
        }
        fn count(&self, method: Method, path_contains: &str) -> usize {
            self.requests()
                .iter()
                .filter(|r| r.method == method && r.path.contains(path_contains))
                .count()
        }
    }

    #[async_trait]
    impl Http for Fake {
        async fn send(&self, req: Request) -> Result<Response> {
            self.seen.lock().unwrap().push(req.clone());
            Ok((self.reply)(&req))
        }
    }

    fn ok(body: Value) -> Response {
        Response { status: 200, body }
    }

    fn prop(id: &str, name: &str, kind: &str) -> Value {
        let mut m = Map::new();
        m.insert("id".into(), json!(id));
        m.insert("name".into(), json!(name));
        m.insert("type".into(), json!(kind));
        m.insert(kind.into(), json!({}));
        Value::Object(m)
    }

    /// A data source whose five columns carry the ids the store remembers,
    /// plus a column the user added that must be left alone.
    fn schema(entries: &[(&str, &str, &str)]) -> Value {
        let mut props = Map::new();
        for (id, name, kind) in entries {
            props.insert((*name).to_string(), prop(id, name, kind));
        }
        json!({ "object": "data_source", "id": "ds_1", "properties": props })
    }

    fn full_entries() -> Vec<(&'static str, &'static str, &'static str)> {
        vec![
            ("title", "Name", "title"),
            ("D%3Ad", "Date", "date"),
            ("n0t3", "Notes", "rich_text"),
            ("l0c8", "Location", "rich_text"),
            ("u1d%5E", "CalDAV UID", "rich_text"),
            ("0wnr", "Owner", "people"),
        ]
    }

    fn known_target() -> NotionTarget {
        NotionTarget {
            data_source_id: "ds_1".into(),
            prop_title: "title".into(),
            prop_date: "D%3Ad".into(),
            prop_notes: "n0t3".into(),
            prop_location: "l0c8".into(),
            prop_uid: "u1d%5E".into(),
        }
    }

    fn event() -> EventFields {
        EventFields {
            uid: "abc@example.com".into(),
            summary: "Standup".into(),
            description: "notes".into(),
            location: "Room 2".into(),
            start: Utc.with_ymd_and_hms(2026, 1, 5, 9, 0, 0).unwrap(),
            end: Some(Utc.with_ymd_and_hms(2026, 1, 5, 9, 30, 0).unwrap()),
            all_day: false,
        }
    }

    // -- ensure_target -----------------------------------------------------

    /// A link that names a database binds to it, without searching.
    ///
    /// Searching by title is right for a cold start under a known parent page
    /// and wrong once a workspace holds two databases called
    /// "notion-bridge calendar" -- which it does the moment somebody links a
    /// second calendar, since every duplicate of the template carries that
    /// name. The id is the only thing that tells them apart, and the fake
    /// panics on `/v1/search` so a regression cannot pass quietly.
    #[tokio::test]
    async fn a_named_database_is_bound_by_id_and_never_searched_for() {
        let http = Fake::new(|req| match (req.method, req.path.as_str()) {
            (Method::Get, "/v1/databases/db_dup") => ok(json!({
                "object": "database",
                "id": "db_dup",
                "data_sources": [{ "id": "ds_dup", "name": "notion-bridge calendar" }],
            })),
            (Method::Get, "/v1/data_sources/ds_dup") => ok(json!({
                "object": "data_source",
                "id": "ds_dup",
                "properties": {
                    "Name": prop("title", "Name", "title"),
                    "Date": prop("dAtE", "Date", "date"),
                    "Notes": prop("nOtE", "Notes", "rich_text"),
                    "Location": prop("lOcA", "Location", "rich_text"),
                    "CalDAV UID": prop("uUiD", "CalDAV UID", "rich_text"),
                },
            })),
            other => panic!("unexpected request {other:?}"),
        });

        let client = NotionClient::with_http(http.clone(), None);
        let target = client
            .ensure_target("a-parent-that-must-not-be-used", Some("db_dup"))
            .await
            .unwrap();

        assert_eq!(target.data_source_id, "ds_dup");
        assert_eq!(target.prop_uid, "uUiD");
    }

    /// And a stale remembered target does not win over the link's id.
    ///
    /// `known` is what this process last saw; the link is what the portal
    /// says this calendar *is*. Letting the first win would quietly keep a
    /// calendar bound to a database it was moved off.
    #[tokio::test]
    async fn a_named_database_outranks_a_remembered_one() {
        let http = Fake::new(|req| match (req.method, req.path.as_str()) {
            (Method::Get, "/v1/databases/db_dup") => ok(json!({
                "object": "database",
                "data_sources": [{ "id": "ds_dup", "name": "notion-bridge calendar" }],
            })),
            (Method::Get, "/v1/data_sources/ds_dup") => ok(json!({
                "object": "data_source",
                "properties": {
                    "Name": prop("title", "Name", "title"),
                    "Date": prop("dAtE", "Date", "date"),
                    "Notes": prop("nOtE", "Notes", "rich_text"),
                    "Location": prop("lOcA", "Location", "rich_text"),
                    "CalDAV UID": prop("uUiD", "CalDAV UID", "rich_text"),
                },
            })),
            other => panic!("unexpected request {other:?}"),
        });

        // `known` points at ds_1, which the fake refuses to serve.
        let client = NotionClient::with_http(http.clone(), Some(known_target()));
        let target = client
            .ensure_target("unused", Some("db_dup"))
            .await
            .unwrap();
        assert_eq!(target.data_source_id, "ds_dup");
    }

    #[tokio::test]
    async fn ensure_target_creates_the_database_when_it_is_absent() {
        let http = Fake::new(|req| match (req.method, req.path.as_str()) {
            (Method::Post, "/v1/search") => ok(json!({ "results": [], "has_more": false })),
            (Method::Post, "/v1/databases") => ok(json!({
                "object": "database",
                "id": "db_new",
                "data_sources": [{ "id": "ds_new", "name": "notion-bridge calendar" }],
            })),
            (Method::Get, "/v1/data_sources/ds_new") => ok(json!({
                "object": "data_source",
                "id": "ds_new",
                "properties": {
                    "Name": prop("title", "Name", "title"),
                    "Date": prop("dAtE", "Date", "date"),
                    "Notes": prop("nOtE", "Notes", "rich_text"),
                    "Location": prop("lOcA", "Location", "rich_text"),
                    "CalDAV UID": prop("uUiD", "CalDAV UID", "rich_text"),
                },
            })),
            other => panic!("unexpected request {other:?}"),
        });

        let client = NotionClient::with_http(http.clone(), None);
        let target = client.ensure_target("parent-page-id", None).await.unwrap();

        let create = http.only(Method::Post, "/v1/databases");
        let body = create.body.unwrap();
        assert_eq!(
            body["parent"],
            json!({ "type": "page_id", "page_id": "parent-page-id" })
        );
        // 2025-09-03: the schema goes under initial_data_source, not at the top.
        let schema = &body["initial_data_source"]["properties"];
        assert_eq!(schema["Name"], json!({ "type": "title", "title": {} }));
        assert_eq!(schema["Date"], json!({ "type": "date", "date": {} }));
        assert_eq!(
            schema["Notes"],
            json!({ "type": "rich_text", "rich_text": {} })
        );
        assert_eq!(
            schema["Location"],
            json!({ "type": "rich_text", "rich_text": {} })
        );
        assert_eq!(
            schema["CalDAV UID"],
            json!({ "type": "rich_text", "rich_text": {} })
        );
        assert_eq!(schema.as_object().unwrap().len(), 5);

        assert_eq!(
            target,
            NotionTarget {
                data_source_id: "ds_new".into(),
                prop_title: "title".into(),
                prop_date: "dAtE".into(),
                prop_notes: "nOtE".into(),
                prop_location: "lOcA".into(),
                prop_uid: "uUiD".into(),
            }
        );
    }

    #[tokio::test]
    async fn ensure_target_reuses_the_database_found_by_title_on_a_cold_start() {
        let http = Fake::new(|req| match (req.method, req.path.as_str()) {
            (Method::Post, "/v1/search") => ok(json!({
                "results": [
                    // Same title, wrong page: not ours.
                    {
                        "object": "data_source", "id": "ds_elsewhere",
                        "title": [{ "plain_text": TARGET_TITLE }],
                        "database_parent": { "type": "page_id", "page_id": "some-other-page" },
                    },
                    {
                        "object": "data_source", "id": "ds_1",
                        "title": [{ "plain_text": TARGET_TITLE }],
                        // Dashed here, undashed in the call: the same page.
                        "database_parent": { "type": "page_id", "page_id": "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee" },
                    },
                ],
                "has_more": false,
            })),
            (Method::Get, "/v1/data_sources/ds_1") => ok(schema(&full_entries())),
            other => panic!("unexpected request {other:?}"),
        });

        let client = NotionClient::with_http(http.clone(), None);
        let target = client
            .ensure_target("aaaaaaaabbbbccccddddeeeeeeeeeeee", None)
            .await
            .unwrap();

        assert_eq!(
            http.count(Method::Post, "/v1/databases"),
            0,
            "must not create a second one"
        );
        assert_eq!(target, known_target());
    }

    #[tokio::test]
    async fn ensure_target_finds_a_renamed_property_by_id_and_adds_nothing() {
        // The user renamed "CalDAV UID" to "key (do not touch)" and "Notes" to
        // "Scratch". Both ids are unchanged, which is the whole point.
        let entries = vec![
            ("title", "Event", "title"),
            ("D%3Ad", "When", "date"),
            ("n0t3", "Scratch", "rich_text"),
            ("l0c8", "Location", "rich_text"),
            ("u1d%5E", "key (do not touch)", "rich_text"),
            ("0wnr", "Owner", "people"),
        ];
        let http = Fake::new(move |req| match (req.method, req.path.as_str()) {
            (Method::Get, "/v1/data_sources/ds_1") => ok(schema(&entries)),
            other => panic!("unexpected request {other:?}"),
        });

        let client = NotionClient::with_http(http.clone(), Some(known_target()));
        let target = client.ensure_target("parent-page-id", None).await.unwrap();

        // Nothing was created and nothing was patched: a rename is not damage.
        assert_eq!(http.count(Method::Post, "/v1/databases"), 0);
        assert_eq!(http.count(Method::Patch, "/v1/data_sources"), 0);
        assert_eq!(http.count(Method::Post, "/v1/search"), 0);
        assert_eq!(target, known_target(), "the ids survive the rename");
    }

    #[tokio::test]
    async fn ensure_target_adds_back_exactly_the_deleted_property() {
        // "Notes" has been deleted. Everything else, including the user's own
        // "Owner" column, is still there and must not be touched.
        let before: Vec<(&str, &str, &str)> = full_entries()
            .into_iter()
            .filter(|(id, _, _)| *id != "n0t3")
            .collect();
        let http = Fake::new(move |req| match (req.method, req.path.as_str()) {
            (Method::Get, "/v1/data_sources/ds_1") => ok(schema(&before)),
            (Method::Patch, "/v1/data_sources/ds_1") => {
                let mut after = full_entries();
                // Recreated, so it comes back with a new id.
                after[2] = ("nEw1", "Notes", "rich_text");
                ok(schema(&after))
            }
            other => panic!("unexpected request {other:?}"),
        });

        let client = NotionClient::with_http(http.clone(), Some(known_target()));
        let target = client.ensure_target("parent-page-id", None).await.unwrap();

        let patch = http.only(Method::Patch, "/v1/data_sources/ds_1");
        let props = patch.body.unwrap()["properties"].clone();
        assert_eq!(
            props,
            json!({ "Notes": { "type": "rich_text", "rich_text": {} } }),
            "exactly one property goes back, and nothing else is mentioned"
        );
        assert_eq!(http.count(Method::Post, "/v1/databases"), 0);

        assert_eq!(target.prop_notes, "nEw1", "the new id is picked up");
        assert_eq!(target.prop_uid, "u1d%5E", "the others are untouched");
        assert_eq!(target.prop_date, "D%3Ad");
    }

    #[tokio::test]
    async fn a_deleted_property_is_not_matched_by_name() {
        // "Notes" was deleted and the user made their own column, also called
        // "Notes". Adopting it by name would mean the bridge overwriting a
        // column that is not its own.
        let mut before: Vec<(&str, &str, &str)> = full_entries()
            .into_iter()
            .filter(|(id, _, _)| *id != "n0t3")
            .collect();
        before.push(("th3rs", "Notes", "rich_text"));
        let http = Fake::new(move |req| match (req.method, req.path.as_str()) {
            (Method::Get, "/v1/data_sources/ds_1") => ok(schema(&before)),
            (Method::Patch, "/v1/data_sources/ds_1") => {
                let mut after = full_entries();
                after[2] = ("0urs", "Notes", "rich_text");
                ok(schema(&after))
            }
            other => panic!("unexpected request {other:?}"),
        });

        let client = NotionClient::with_http(http.clone(), Some(known_target()));
        let target = client.ensure_target("parent-page-id", None).await.unwrap();

        assert_ne!(
            target.prop_notes, "th3rs",
            "the user's column is not adopted"
        );
        assert_eq!(http.count(Method::Patch, "/v1/data_sources/ds_1"), 1);
    }

    #[tokio::test]
    async fn ensure_target_recreates_the_database_when_the_stored_one_is_gone() {
        let http = Fake::new(|req| match (req.method, req.path.as_str()) {
            (Method::Get, "/v1/data_sources/ds_1") => Response {
                status: 404,
                body: json!({ "object": "error", "code": "object_not_found", "message": "gone" }),
            },
            (Method::Post, "/v1/search") => ok(json!({ "results": [] })),
            (Method::Post, "/v1/databases") => {
                ok(json!({ "id": "db_2", "data_sources": [{ "id": "ds_2" }] }))
            }
            (Method::Get, "/v1/data_sources/ds_2") => ok(json!({
                "id": "ds_2",
                "properties": {
                    "Name": prop("title", "Name", "title"),
                    "Date": prop("d2", "Date", "date"),
                    "Notes": prop("n2", "Notes", "rich_text"),
                    "Location": prop("l2", "Location", "rich_text"),
                    "CalDAV UID": prop("u2", "CalDAV UID", "rich_text"),
                },
            })),
            other => panic!("unexpected request {other:?}"),
        });

        let client = NotionClient::with_http(http.clone(), Some(known_target()));
        let target = client.ensure_target("parent-page-id", None).await.unwrap();
        assert_eq!(target.data_source_id, "ds_2");
        assert_eq!(target.prop_uid, "u2");
    }

    // -- find_by_uid -------------------------------------------------------

    #[tokio::test]
    async fn find_by_uid_filters_on_the_property_id() {
        let http = Fake::new(|req| match (req.method, req.path.as_str()) {
            (Method::Post, "/v1/data_sources/ds_1/query") => {
                ok(json!({ "results": [{ "id": "page_7" }], "has_more": false }))
            }
            other => panic!("unexpected request {other:?}"),
        });

        let client = NotionClient::with_http(http.clone(), None);
        let found = client
            .find_by_uid(&known_target(), "abc@example.com")
            .await
            .unwrap();
        assert_eq!(found.as_deref(), Some("page_7"));

        let body = http.only(Method::Post, "/query").body.unwrap();
        assert_eq!(
            body["filter"],
            json!({ "property": "u1d%5E", "rich_text": { "equals": "abc@example.com" } })
        );
        // The id, not the name: the name is what breaks on a rename.
        assert_ne!(body["filter"]["property"], json!("CalDAV UID"));
    }

    #[tokio::test]
    async fn find_by_uid_is_none_when_nothing_matches() {
        let http = Fake::new(|_| ok(json!({ "results": [], "has_more": false })));
        let client = NotionClient::with_http(http, None);
        assert_eq!(
            client.find_by_uid(&known_target(), "nope").await.unwrap(),
            None
        );
    }

    // -- writing -----------------------------------------------------------

    #[tokio::test]
    async fn an_all_day_date_serialises_without_a_time() {
        let http = Fake::new(|_| ok(json!({ "id": "page_1" })));
        let client = NotionClient::with_http(http.clone(), None);

        let timed = event();
        client.create_page(&known_target(), &timed).await.unwrap();

        let all_day = EventFields {
            start: Utc.with_ymd_and_hms(2026, 1, 5, 0, 0, 0).unwrap(),
            end: Some(Utc.with_ymd_and_hms(2026, 1, 7, 0, 0, 0).unwrap()),
            all_day: true,
            ..event()
        };
        client.create_page(&known_target(), &all_day).await.unwrap();

        let reqs = http.requests();
        let a = &reqs[0].body.as_ref().unwrap()["properties"]["D%3Ad"]["date"];
        let b = &reqs[1].body.as_ref().unwrap()["properties"]["D%3Ad"]["date"];

        assert_eq!(
            a,
            &json!({ "start": "2026-01-05T09:00:00Z", "end": "2026-01-05T09:30:00Z", "time_zone": null })
        );
        assert_eq!(
            b,
            &json!({ "start": "2026-01-05", "end": "2026-01-07", "time_zone": null })
        );
        assert_ne!(a, b);
        // Midnight is a different claim about the event than "all day".
        assert_ne!(b["start"], json!("2026-01-05T00:00:00Z"));
        assert!(!b["start"].as_str().unwrap().contains('T'));
    }

    #[tokio::test]
    async fn create_page_parents_on_the_data_source_and_writes_five_fields_by_id() {
        let http = Fake::new(|_| ok(json!({ "id": "page_9" })));
        let client = NotionClient::with_http(http.clone(), None);
        let id = client.create_page(&known_target(), &event()).await.unwrap();
        assert_eq!(id, "page_9");

        let body = http.only(Method::Post, "/v1/pages").body.unwrap();
        assert_eq!(
            body["parent"],
            json!({ "type": "data_source_id", "data_source_id": "ds_1" })
        );
        let props = body["properties"].as_object().unwrap();
        assert_eq!(props.len(), 5);
        assert_eq!(
            props["title"]["title"][0]["text"]["content"],
            json!("Standup")
        );
        assert_eq!(
            props["u1d%5E"]["rich_text"][0]["text"]["content"],
            json!("abc@example.com")
        );
        assert_eq!(
            props["l0c8"]["rich_text"][0]["text"]["content"],
            json!("Room 2")
        );
    }

    #[tokio::test]
    async fn an_empty_field_is_written_as_an_empty_rich_text() {
        let http = Fake::new(|_| ok(json!({ "id": "page_9" })));
        let client = NotionClient::with_http(http.clone(), None);
        let fields = EventFields {
            description: String::new(),
            ..event()
        };
        client.create_page(&known_target(), &fields).await.unwrap();
        let body = http.only(Method::Post, "/v1/pages").body.unwrap();
        assert_eq!(body["properties"]["n0t3"]["rich_text"], json!([]));
    }

    #[tokio::test]
    async fn a_long_description_is_split_rather_than_rejected() {
        let http = Fake::new(|_| ok(json!({ "id": "page_9" })));
        let client = NotionClient::with_http(http.clone(), None);
        let fields = EventFields {
            description: "x".repeat(4500),
            ..event()
        };
        client.create_page(&known_target(), &fields).await.unwrap();
        let body = http.only(Method::Post, "/v1/pages").body.unwrap();
        let parts = body["properties"]["n0t3"]["rich_text"]
            .as_array()
            .unwrap()
            .clone();
        assert_eq!(parts.len(), 3);
        for p in &parts {
            assert!(p["text"]["content"].as_str().unwrap().len() <= RICH_TEXT_LIMIT);
        }
    }

    #[tokio::test]
    async fn update_page_patches_the_page_and_sends_no_parent() {
        let http = Fake::new(|_| ok(json!({ "id": "page_3" })));
        let client = NotionClient::with_http(http.clone(), None);
        client
            .update_page(&known_target(), "page_3", &event())
            .await
            .unwrap();
        let req = http.only(Method::Patch, "/v1/pages/page_3");
        let body = req.body.unwrap();
        assert!(body.get("parent").is_none());
        assert_eq!(body["properties"].as_object().unwrap().len(), 5);
    }

    #[tokio::test]
    async fn archive_page_trashes_and_never_deletes() {
        let http = Fake::new(|_| ok(json!({ "id": "page_3", "in_trash": true })));
        let client = NotionClient::with_http(http.clone(), None);
        client.archive_page("page_3").await.unwrap();
        let req = http.only(Method::Patch, "/v1/pages/page_3");
        assert_eq!(req.body, Some(json!({ "in_trash": true })));
        assert!(http.requests().iter().all(|r| r.method != Method::Get));
    }

    // -- changed_since -----------------------------------------------------

    #[tokio::test]
    async fn changed_since_filters_on_last_edited_time_and_follows_the_cursor() {
        let page = |id: &str, uid: &str| {
            json!({
                "id": id,
                "last_edited_time": "2026-01-06T10:00:00.000Z",
                "properties": {
                    "Event": { "id": "title", "type": "title",
                               "title": [{ "plain_text": "Standup" }] },
                    "When": { "id": "D%3Ad", "type": "date",
                              "date": { "start": "2026-01-05T09:00:00.000Z",
                                        "end": "2026-01-05T09:30:00.000Z" } },
                    "Scratch": { "id": "n0t3", "type": "rich_text",
                                 "rich_text": [{ "plain_text": "notes" }] },
                    "Location": { "id": "l0c8", "type": "rich_text",
                                  "rich_text": [{ "plain_text": "Room 2" }] },
                    "key": { "id": "u1d%5E", "type": "rich_text",
                             "rich_text": [{ "plain_text": uid }] },
                }
            })
        };
        let http = Fake::new(move |req| {
            let body = req.body.clone().unwrap();
            if body.get("start_cursor").is_none() {
                ok(json!({
                    "results": [page("p1", "one@example.com")],
                    "has_more": true,
                    "next_cursor": "c2",
                }))
            } else {
                ok(json!({
                    "results": [
                        page("p2", "two@example.com"),
                        // A row somebody typed in by hand: no date, no event.
                        { "id": "p3", "last_edited_time": "2026-01-06T10:00:00.000Z",
                          "properties": {} },
                    ],
                    "has_more": false,
                    "next_cursor": null,
                }))
            }
        });

        let client = NotionClient::with_http(http.clone(), None);
        let since = Utc.with_ymd_and_hms(2026, 1, 6, 0, 0, 0).unwrap();
        let out = client
            .changed_since(&known_target(), Some(since))
            .await
            .unwrap();

        let first = http.requests()[0].body.clone().unwrap();
        assert_eq!(
            first["filter"],
            json!({
                "timestamp": "last_edited_time",
                "last_edited_time": { "after": "2026-01-06T00:00:00Z" },
            })
        );
        assert_eq!(http.count(Method::Post, "/query"), 2);
        assert_eq!(
            http.requests()[1].body.clone().unwrap()["start_cursor"],
            json!("c2")
        );

        assert_eq!(out.len(), 2, "the dateless row is skipped, not an error");
        assert_eq!(out[0].0, "p1");
        // Read back by id, from a page whose columns have all been renamed.
        assert_eq!(out[0].1.uid, "one@example.com");
        assert_eq!(out[0].1.summary, "Standup");
        assert_eq!(out[0].1.description, "notes");
        assert_eq!(out[0].1.location, "Room 2");
        assert!(!out[0].1.all_day);
        assert_eq!(
            out[0].1.start,
            Utc.with_ymd_and_hms(2026, 1, 5, 9, 0, 0).unwrap()
        );
        assert_eq!(out[1].0, "p2");
    }

    #[tokio::test]
    async fn changed_since_reads_an_all_day_page_back_as_all_day() {
        let http = Fake::new(|_| {
            ok(json!({
                "results": [{
                    "id": "p1",
                    "last_edited_time": "2026-01-06T10:00:00.000Z",
                    "properties": {
                        "When": { "id": "D%3Ad", "type": "date",
                                  "date": { "start": "2026-01-05", "end": "2026-01-07" } },
                    },
                }],
                "has_more": false,
            }))
        });
        let client = NotionClient::with_http(http, None);
        let out = client.changed_since(&known_target(), None).await.unwrap();
        assert!(out[0].1.all_day);
        assert_eq!(
            out[0].1.start,
            Utc.with_ymd_and_hms(2026, 1, 5, 0, 0, 0).unwrap()
        );
        assert_eq!(
            out[0].1.end,
            Some(Utc.with_ymd_and_hms(2026, 1, 7, 0, 0, 0).unwrap())
        );
    }

    #[tokio::test]
    async fn changed_since_without_a_timestamp_sends_no_filter() {
        let http = Fake::new(|_| ok(json!({ "results": [], "has_more": false })));
        let client = NotionClient::with_http(http.clone(), None);
        client.changed_since(&known_target(), None).await.unwrap();
        let body = http.only(Method::Post, "/query").body.unwrap();
        assert!(body.get("filter").is_none());
    }

    // -- errors ------------------------------------------------------------

    #[tokio::test]
    async fn an_api_error_becomes_a_protocol_error() {
        let http = Fake::new(|_| Response {
            status: 400,
            body: json!({
                "object": "error",
                "status": 400,
                "code": "validation_error",
                "message": "body failed validation",
            }),
        });
        let client = NotionClient::with_http(http, None);
        let err = client
            .find_by_uid(&known_target(), "abc")
            .await
            .unwrap_err();
        // `Rejected`, not `Protocol`, and the difference decides whether one
        // bad event stops a calendar. Notion judged the content here; it will
        // judge it the same way every time, so the sync loop skips it and
        // records it rather than retrying the batch forever. A `Protocol`
        // error is the opposite claim -- the response made no sense -- and
        // that one should keep failing until somebody looks.
        match &err {
            Error::Rejected(msg) => {
                assert!(msg.contains("validation_error"), "{msg}");
                assert!(msg.contains("400"), "{msg}");
            }
            other => panic!("expected Rejected, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_four_hundred_that_is_not_a_validation_error_still_stops_the_pass() {
        // The carve-out is `validation_error` and nothing else. A 400 for a
        // malformed request is this bridge's bug, and skipping past it would
        // hide a defect behind a tidy "skipped one event" warning.
        let http = Fake::new(|_| Response {
            status: 400,
            body: json!({
                "object": "error",
                "status": 400,
                "code": "invalid_request_url",
                "message": "the url is not valid",
            }),
        });
        let client = NotionClient::with_http(http, None);
        let err = client
            .find_by_uid(&known_target(), "abc")
            .await
            .unwrap_err();
        assert!(matches!(err, Error::Protocol(_)), "{err:?}");
    }

    #[tokio::test]
    async fn a_server_error_becomes_a_transport_error() {
        // 5xx and 429 might be a different answer in a minute; a 4xx will not.
        for status in [429u16, 502] {
            let http = Fake::new(move |_| Response {
                status,
                body: json!({ "object": "error", "code": "service_unavailable",
                              "message": "try later" }),
            });
            let client = NotionClient::with_http(http, None);
            let err = client
                .create_page(&known_target(), &event())
                .await
                .unwrap_err();
            assert!(matches!(err, Error::Transport(_)), "{status}: {err:?}");
        }
    }

    #[tokio::test]
    async fn an_error_with_no_body_still_becomes_an_error() {
        let http = Fake::new(|_| Response {
            status: 500,
            body: Value::Null,
        });
        let client = NotionClient::with_http(http, None);
        let err = client.archive_page("page_1").await.unwrap_err();
        assert!(matches!(err, Error::Transport(_)), "{err:?}");
    }

    #[tokio::test]
    async fn a_nonsense_success_body_is_an_error_and_not_a_panic() {
        let http = Fake::new(|_| ok(json!({ "nothing": "useful" })));
        let client = NotionClient::with_http(http, None);
        let err = client
            .create_page(&known_target(), &event())
            .await
            .unwrap_err();
        assert!(matches!(err, Error::Protocol(_)), "{err:?}");
    }

    // -- headers -----------------------------------------------------------

    #[test]
    fn every_request_carries_the_2025_09_03_version_and_the_token() {
        let h = default_headers("secret-token").unwrap();
        assert_eq!(h["Notion-Version"], "2025-09-03");
        assert_eq!(NOTION_VERSION, "2025-09-03");
        assert_eq!(h[reqwest::header::AUTHORIZATION], "Bearer secret-token");
        assert_eq!(h[reqwest::header::CONTENT_TYPE], "application/json");
    }

    #[test]
    fn a_token_that_cannot_be_a_header_is_an_error_and_not_a_panic() {
        assert!(default_headers("line\nbreak").is_err());
    }

    #[test]
    fn ids_compare_the_same_dashed_or_not() {
        assert!(same_id(
            "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee",
            "AAAAAAAABBBBCCCCDDDDEEEEEEEEEEEE"
        ));
        assert!(!same_id("aaaaaaaa", "bbbbbbbb"));
    }
}
