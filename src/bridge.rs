//! Turning one calendar change into one Notion page.
//!
//! This is where the four pieces meet, and where the two rules that are easy
//! to state and easy to get wrong actually live: do not act on your own echo,
//! and leave a trace before calling an API that cannot be asked twice.

use crate::mapping;
use crate::ports::{Calendar, Error, Notion, Result, Store};
use crate::types::{Change, ChangeKind, Link, LinkState, NotionTarget};

/// Everything the handler needs, so the loop can stay a loop.
pub struct Bridge<'a> {
    pub calendar_uri: &'a str,
    pub notion: &'a dyn Notion,
    pub store: &'a dyn Store,
    pub target: &'a NotionTarget,
    /// Where to record what was done, for the portal to show. `None` in
    /// tests and when the bridge runs without a portal: the log describes
    /// the work, it is not part of it, so its absence changes nothing about
    /// what gets synced.
    pub log: Option<&'a sqlx::PgPool>,
}

impl Bridge<'_> {
    /// One line in the portal's sync log. Swallows its own failures; see
    /// `synclog`.
    async fn note(
        &self,
        direction: &str,
        action: crate::synclog::Action,
        entry: crate::synclog::Entry<'_>,
    ) {
        crate::synclog::record(self.log, self.calendar_uri, direction, action, entry).await;
        if matches!(action, crate::synclog::Action::Failed) {
            return;
        }
        // Trimmed on the way out of a successful write. There is no
        // scheduler here, and the only moment the table is known to have
        // grown is the moment something was added to it.
        crate::synclog::trim(
            self.log,
            self.calendar_uri,
            crate::synclog::KEEP_PER_CALENDAR,
        )
        .await;
    }

    pub async fn apply(&self, change: &Change) -> Result<()> {
        match &change.kind {
            ChangeKind::Present { ics, etag } => self.present(&change.href, ics, etag).await,
            ChangeKind::Gone => self.gone(&change.href).await,
        }
    }

    async fn present(&self, href: &str, ics: &str, etag: &str) -> Result<()> {
        let existing = self.store.link_by_href(self.calendar_uri, href).await?;

        // The echo. A change carrying the tag this bridge last wrote is the
        // calendar repeating what it was told, not a person editing. Pushing
        // it to Notion would edit Notion, which would come back as a Notion
        // change, which would be written to the calendar -- and round it
        // goes. caldav-rs derives the tag from the content, so identical
        // content really does mean an identical tag.
        if existing.as_ref().and_then(|l| l.etag_we_wrote.as_deref()) == Some(etag) {
            tracing::debug!(href, etag, "skipping our own echo");
            // The loop-breaker working. It is otherwise completely silent, so
            // without this counter the only way to know the guard still
            // fires is that the bridge has not melted down yet.
            crate::metrics::echo_suppressed(crate::metrics::CALENDAR_TO_NOTION, "etag");
            return Ok(());
        }

        let Some(fields) = mapping::fields_from_ics(ics) else {
            // Not an error: a VTODO, a VFREEBUSY, or something this bridge
            // has no column for. Refusing the batch over it would stop every
            // other event from syncing.
            tracing::warn!(href, "no event fields in this object; leaving it alone");
            return Ok(());
        };

        let outcome = match existing {
            Some(link) if link.state == LinkState::Linked => {
                let page = link.notion_page_id.clone().ok_or_else(|| {
                    Error::Storage(format!("link {href} is linked with no page id"))
                })?;
                self.notion.update_page(self.target, &page, &fields).await?;
                self.store
                    .put_link(&Link {
                        uid: fields.uid.clone(),
                        ..link
                    })
                    .await
            }
            // Archived, then seen again: the page is in Notion's trash and
            // this bridge does not fish it out. A fresh page is made instead,
            // which loses whatever was edited on the trashed one -- it was in
            // the trash, so that is the lesser loss, but it is a loss and not
            // an accident.
            other => {
                let revived = matches!(&other, Some(l) if l.state == LinkState::Archived);
                if revived {
                    tracing::info!(href, "previously archived; creating a new page");
                }
                self.create(href, &fields).await
            }
        };

        // A rejection is recorded here, against the event's own name, and
        // then handed back for `sync_once` to skip.
        //
        // This is the half that makes skipping safe. The sync loop refuses
        // to step over a change that failed, and rightly -- that is how a
        // bridge loses an event silently. The exception is a change the
        // provider will refuse forever, and the only reason it can be an
        // exception is that it lands in the sync log the portal shows, with
        // the summary somebody will recognise and the provider's own
        // sentence about what is wrong with it.
        //
        // Without this the deadlock is merely traded for a disappearance.
        if let Err(Error::Rejected(why)) = &outcome {
            tracing::warn!(href, summary = %fields.summary, reason = %why, "refused by notion");
            self.note(
                crate::synclog::CALENDAR_TO_NOTION,
                crate::synclog::Action::Failed,
                crate::synclog::Entry {
                    summary: Some(&fields.summary),
                    uid: Some(&fields.uid),
                    notion_page_id: None,
                    detail: Some(why.clone()),
                },
            )
            .await;
        }
        outcome
    }

    async fn create(&self, href: &str, fields: &crate::types::EventFields) -> Result<()> {
        // Written *before* the API call, not after. Notion has no idempotency
        // key, so a crash between "page created" and "page id stored" would
        // otherwise leave an orphan that the next pass cannot see and would
        // duplicate. This row is the trace that makes the next pass able to
        // ask the right question.
        self.store
            .put_link(&Link {
                calendar_uri: self.calendar_uri.to_string(),
                href: href.to_string(),
                uid: fields.uid.clone(),
                notion_page_id: None,
                state: LinkState::Creating,
                etag_we_wrote: None,
                notion_edited: None,
            })
            .await?;

        // And this is the question: the UID lives on the page, so Notion can
        // be asked whether it already has one. That turns an API with no
        // request key into one that can be retried.
        let (page, action) = match self.notion.find_by_uid(self.target, &fields.uid).await? {
            Some(found) => {
                tracing::info!(href, page = %found, "page already existed; adopting it");
                self.notion.update_page(self.target, &found, fields).await?;
                (found, crate::synclog::Action::Updated)
            }
            None => (
                self.notion.create_page(self.target, fields).await?,
                crate::synclog::Action::Created,
            ),
        };

        // Recorded after the write, not before: this says what happened, and
        // a row written first would claim a page that a failing call never
        // made. `leave_a_trace_first` above is the opposite case and for the
        // opposite reason -- it guards an API that cannot be asked twice.
        self.note(
            crate::synclog::CALENDAR_TO_NOTION,
            action,
            crate::synclog::Entry {
                summary: Some(&fields.summary),
                uid: Some(&fields.uid),
                notion_page_id: Some(&page),
                detail: None,
            },
        )
        .await;

        self.store
            .put_link(&Link {
                calendar_uri: self.calendar_uri.to_string(),
                href: href.to_string(),
                uid: fields.uid.clone(),
                notion_page_id: Some(page),
                state: LinkState::Linked,
                etag_we_wrote: None,
                notion_edited: None,
            })
            .await
    }

    async fn gone(&self, href: &str) -> Result<()> {
        let Some(link) = self.store.link_by_href(self.calendar_uri, href).await? else {
            // Never seen it. A sync report keeps describing a deletion until
            // the token moves past it, so arriving here twice is normal.
            return Ok(());
        };
        if link.state == LinkState::Archived {
            return Ok(());
        }
        if let Some(page) = &link.notion_page_id {
            self.notion.archive_page(page).await?;
            // No summary: the event is gone from the calendar and the title
            // went with it. The uid is what is left to recognise it by, and
            // the previous entries for this uid carry the name.
            self.note(
                crate::synclog::CALENDAR_TO_NOTION,
                crate::synclog::Action::Deleted,
                crate::synclog::Entry {
                    uid: Some(&link.uid),
                    notion_page_id: Some(page),
                    ..Default::default()
                },
            )
            .await;
        }
        // The row stays. A later change for the same href has to be
        // recognisable as a revival rather than a first sighting.
        self.store
            .put_link(&Link {
                state: LinkState::Archived,
                ..link
            })
            .await
    }
}

/// Resolves the Notion side once per pass: creates the database if it is
/// missing, puts back any column that has been deleted, and remembers the ids.
pub async fn ensure_target(
    notion: &dyn Notion,
    store: &dyn Store,
    calendar_uri: &str,
    parent_page_id: &str,
    database_id: Option<&str>,
) -> Result<NotionTarget> {
    let target = notion.ensure_target(parent_page_id, database_id).await?;
    store.set_target(calendar_uri, &target).await?;
    Ok(target)
}

/// Writes one Notion edit back to the calendar.
///
/// Through HTTP, like any other client, so the server validates it -- rather
/// than reaching into its database, where nothing would.
pub async fn push_to_calendar(
    calendar: &dyn Calendar,
    store: &dyn Store,
    calendar_uri: &str,
    link: &Link,
    fields: &crate::types::EventFields,
    current_ics: &str,
    current_etag: &str,
) -> Result<()> {
    let Some(updated) = mapping::apply_fields_to_ics(current_ics, fields) else {
        tracing::warn!(href = %link.href, "cannot rewrite this object; leaving it alone");
        return Ok(());
    };
    if updated == current_ics {
        // Nothing moved. Writing anyway would change the ETag, which the next
        // sync would report as a change, which would be pushed to Notion.
        return Ok(());
    }
    let new_etag = calendar
        .put(&link.href, &updated, Some(current_etag))
        .await?;
    // Recorded here and nowhere else: this is the one tag the bridge wrote,
    // and it is what the next sync pass compares against to recognise its
    // own echo.
    store
        .put_link(&Link {
            etag_we_wrote: Some(new_etag),
            ..link.clone()
        })
        .await?;
    let _ = calendar_uri;
    Ok(())
}

/// The key the watermark is stored under.
///
/// It shares the cursor table with the calendar's sync token rather than
/// getting one of its own: both answer "how far has this direction got?",
/// and the only difference is that one value is a token the server issued
/// and the other is a timestamp Notion issued.
/// The Notion-side watermark, as a `sync_cursor` key.
///
/// Per calendar, and that is not cosmetic. This used to be the bare constant
/// `"notion:last-edited"`, shared by every pass. With one calendar that is
/// correct and with two it loses edits silently: whichever link runs last
/// writes the newest `last_edited_time` it saw, and the other link's next
/// pass asks Notion for changes *after* that -- skipping every edit in its
/// own database that happened in between. Nothing errors; the events simply
/// never arrive.
pub fn notion_cursor_key(calendar_uri: &str) -> String {
    format!("notion:last-edited:{calendar_uri}")
}

/// How far back to re-ask.
///
/// The docs say the comparison is made to millisecond precision but do not
/// say whether `after` includes the boundary. Rather than depend on the
/// answer, the window is walked back a little and the overlap is absorbed by
/// the work being idempotent. Re-reading a page costs a request; missing one
/// is a change that never arrives and never shows up as an error.
pub const OVERLAP: chrono::Duration = chrono::Duration::seconds(5);

/// One pass of the Notion-to-calendar direction.
///
/// Instrumented inside the function rather than at the call site, which is
/// the opposite of the calendar direction -- there, `sync_once` retries
/// itself and the span had to wrap the retry. Here one call is one pass, so
/// the span belongs where the work is and the caller stays a `loop`.
pub async fn pull_from_notion(
    notion: &dyn Notion,
    calendar: &dyn Calendar,
    store: &dyn Store,
    calendar_uri: &str,
    target: &NotionTarget,
    log: Option<&sqlx::PgPool>,
) -> Result<()> {
    use tracing::Instrument;

    let span = tracing::info_span!(
        "bridge.pass",
        direction = crate::metrics::NOTION_TO_CALENDAR,
        // The data source id, not the page titles or anything in them. It
        // identifies which database the bridge is talking to, which is the
        // only part of this that is an operational fact.
        data_source = %target.data_source_id,
        changes = tracing::field::Empty,
        "otel.status_code" = tracing::field::Empty,
    );
    let started = std::time::Instant::now();
    let (outcome, applied) = pull_pass(notion, calendar, store, calendar_uri, target, log)
        .instrument(span)
        .await;
    crate::metrics::pass(
        crate::metrics::NOTION_TO_CALENDAR,
        started.elapsed().as_secs_f64(),
        applied,
        outcome.is_ok(),
    );
    outcome
}

/// The pass itself. Split out so the span above wraps exactly one call and
/// the counting is not tangled into the early returns.
async fn pull_pass(
    notion: &dyn Notion,
    calendar: &dyn Calendar,
    store: &dyn Store,
    calendar_uri: &str,
    target: &NotionTarget,
    log: Option<&sqlx::PgPool>,
) -> (Result<()>, u64) {
    let span = tracing::Span::current();
    let mut applied: u64 = 0;
    let outcome = async {
        let since = store
            .token(&notion_cursor_key(calendar_uri))
            .await?
            .filter(|s| !s.is_empty())
            .and_then(|s| chrono::DateTime::parse_from_rfc3339(&s).ok())
            .map(|t| t.with_timezone(&chrono::Utc));
        // Reported before the pass rather than after, so an age is available
        // even when the pass that follows fails. A bridge that cannot reach
        // Notion is exactly when "how far behind is it" needs an answer, and
        // a gauge that only updates on success goes quiet precisely then.
        if let Some(mark) = since {
            crate::metrics::notion_watermark(calendar_uri, mark);
        }

        let pages = notion
            .changed_since(target, since.map(|t| t - OVERLAP))
            .await?;

        let ctx = Pull {
            notion,
            target,
            calendar,
            store,
            calendar_uri,
            log,
        };

        let mut newest = since;
        for (page_id, fields, edited) in pages {
            // Only a page that actually moved something counts. A pass that
            // re-reads the five-second overlap window and writes nothing has
            // applied no changes, and calling that "15 changes applied" would
            // make an idle bridge look permanently busy -- which is the exact
            // reading this instrumentation exists to make impossible.
            if apply_notion_page(&ctx, &page_id, &fields, edited).await? {
                applied += 1;
            }
            newest = Some(match newest {
                Some(n) if n >= edited => n,
                _ => edited,
            });
        }

        // Stored last, and stored as Notion's own value rather than this
        // machine's clock. A watermark taken from the local clock loses every
        // page edited inside the skew, silently and permanently.
        if let Some(mark) = newest {
            store
                .set_token(&notion_cursor_key(calendar_uri), &mark.to_rfc3339())
                .await?;
            crate::metrics::notion_watermark(calendar_uri, mark);
        }
        Ok(())
    }
    .await;

    // `as i64`: see the same cast in `sync.rs`. u64 does not survive
    // tracing-opentelemetry as a number.
    span.record("changes", applied as i64);
    if outcome.is_err() {
        span.record("otel.status_code", "ERROR");
    }
    (outcome, applied)
}

/// `Ok(true)` when this page caused a write to the calendar, `Ok(false)` when
/// it was recognised as already applied or as the calendar's own echo.
/// The context a pull pass carries from end to end. Grouped into a struct
/// rather than passed as five parameters because `apply_notion_page` was then
/// at eight arguments, one over clippy's threshold, and `-D warnings` turned
/// that into a failing build -- which skipped `Build & Push`, which is why
/// the bridge's running image had no OpenTelemetry in it at all.
///
/// Grouping is the right shape regardless: every field here becomes per-link
/// once the bridge serves more than one Notion database, so they will travel
/// together anyway.
struct Pull<'a> {
    notion: &'a dyn Notion,
    target: &'a NotionTarget,
    calendar: &'a dyn Calendar,
    store: &'a dyn Store,
    calendar_uri: &'a str,
    /// The portal's pool, for the sync log. See `Bridge::log`.
    log: Option<&'a sqlx::PgPool>,
}

async fn apply_notion_page(
    ctx: &Pull<'_>,
    page_id: &str,
    fields: &crate::types::EventFields,
    edited: chrono::DateTime<chrono::Utc>,
) -> Result<bool> {
    // Destructured here so the body below reads exactly as it did when these
    // were five separate parameters.
    let Pull {
        notion,
        target,
        calendar,
        store,
        calendar_uri,
        log,
    } = *ctx;
    // A page authored in Notion has no UID yet -- the column is only filled
    // by events that arrived from the calendar. Minting one here is what
    // makes this direction work at all; without it `apply_fields_to_ics`
    // refuses the object and the page never reaches the calendar, forever,
    // one WARN per pass.
    //
    // Derived from the page id rather than random, so a retry computes the
    // same UID, names the same resource, and is the same request rather than
    // a second event.
    let mut fields = fields.clone();
    let minted = fields.uid.trim().is_empty();
    if minted {
        fields.uid = crate::mapping::uid_for_page(page_id);
    }
    let fields = &fields;

    let link = store.link_by_uid(calendar_uri, &fields.uid).await?;

    // The overlap window hands back pages that were already applied. This is
    // not the echo guard -- it is the guard against re-reading the same edit
    // -- and it only has to be cheap.
    if link.as_ref().and_then(|l| l.notion_edited) == Some(edited) {
        // Not an echo in the loop sense -- nothing is going round -- but it
        // is the same shape of saved write, and counting it separately keeps
        // the `identical` series meaning only the real guard. The overlap
        // window exists to re-ask for five seconds of pages, so this should
        // always be non-zero; a zero here means the window stopped
        // overlapping and pages are being missed at the boundary.
        crate::metrics::echo_suppressed(crate::metrics::NOTION_TO_CALENDAR, "already_applied");
        return Ok(false);
    }

    let (href, current) = match &link {
        Some(l) => (l.href.clone(), calendar.get(&l.href).await?),
        None => {
            let href = format!(
                "{}{}.ics",
                if calendar_uri.ends_with('/') {
                    calendar_uri.to_string()
                } else {
                    format!("{calendar_uri}/")
                },
                fields.uid
            );
            let current = calendar.get(&href).await?;
            (href, current)
        }
    };

    let (base, if_match) = match &current {
        Some((ics, etag)) => (ics.clone(), Some(etag.clone())),
        // Nothing there: build the smallest object the rewriter can fill in,
        // rather than a second serialiser that would drift from the first.
        None => (
            crate::mapping::skeleton(
                &fields.uid,
                &chrono::Utc::now().format("%Y%m%dT%H%M%SZ").to_string(),
            ),
            None,
        ),
    };

    let Some(updated) = crate::mapping::apply_fields_to_ics(&base, fields) else {
        tracing::warn!(href, "cannot rewrite this object; leaving it alone");
        return Ok(false);
    };

    // The echo guard for this direction, and it needs no bookkeeping: if the
    // calendar already says exactly this, the change came from the calendar
    // in the first place. caldav-rs derives its tag from the content, so not
    // writing means no new tag, which means nothing to echo back.
    // Measured, 2026-11-26, against a real caldav-rs and a stub Notion: this
    // branch never fires for an object that already exists. `apply_fields_to_ics`
    // ends by setting DTSTAMP to `Utc::now()` (and bumping SEQUENCE) whenever the
    // object has one, so `updated` is never byte-identical to `current_ics` --
    // and every Notion poll that sees a bumped `last_edited_time` writes the
    // calendar again with no field having changed. The outbound `etag` guard
    // then absorbs the echo, which is why this has never shown up as a loop.
    //
    // Left as it is and counted rather than fixed here: the fix belongs in
    // `mapping`, where the comparison would have to happen before the DTSTAMP
    // bump rather than after it, and that is a behaviour change with its own
    // tests to write. The counter is what makes the claim checkable -- when
    // the fix lands, this series stops being flat at zero.
    if Some(&updated) == current.as_ref().map(|(ics, _)| ics) {
        crate::metrics::echo_suppressed(crate::metrics::NOTION_TO_CALENDAR, "identical");
        store_edited(store, calendar_uri, &href, page_id, fields, edited, None).await?;
        return Ok(false);
    }

    let new_etag = calendar.put(&href, &updated, if_match.as_deref()).await?;
    if minted {
        // Written back so the page carries the key everything else looks it
        // up by. Done after the calendar write rather than before: if this
        // fails, the next pass mints the same UID from the same page id and
        // simply tries again.
        notion.update_page(target, page_id, fields).await?;
    }
    store_edited(
        store,
        calendar_uri,
        &href,
        page_id,
        fields,
        edited,
        Some(new_etag),
    )
    .await?;

    // Created when the calendar had nothing at this href, updated otherwise.
    // `current` is what the calendar held before this write, which is the
    // only thing here that can tell the two apart.
    crate::synclog::record(
        log,
        calendar_uri,
        crate::synclog::NOTION_TO_CALENDAR,
        if current.is_none() {
            crate::synclog::Action::Created
        } else {
            crate::synclog::Action::Updated
        },
        crate::synclog::Entry {
            summary: Some(&fields.summary),
            uid: Some(&fields.uid),
            notion_page_id: Some(page_id),
            detail: None,
        },
    )
    .await;
    crate::synclog::trim(log, calendar_uri, crate::synclog::KEEP_PER_CALENDAR).await;
    Ok(true)
}

#[allow(clippy::too_many_arguments)]
async fn store_edited(
    store: &dyn Store,
    calendar_uri: &str,
    href: &str,
    page_id: &str,
    fields: &crate::types::EventFields,
    edited: chrono::DateTime<chrono::Utc>,
    wrote: Option<String>,
) -> Result<()> {
    let existing = store.link_by_href(calendar_uri, href).await?;
    store
        .put_link(&Link {
            calendar_uri: calendar_uri.to_string(),
            href: href.to_string(),
            uid: fields.uid.clone(),
            notion_page_id: Some(page_id.to_string()),
            state: LinkState::Linked,
            // Only replaced when something was actually written. Clearing it
            // on a no-op would throw away the tag the other direction needs
            // to recognise its own echo.
            etag_we_wrote: wrote.or(existing.as_ref().and_then(|l| l.etag_we_wrote.clone())),
            notion_edited: Some(edited),
        })
        .await
}
