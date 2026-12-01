//! The loop: ask what changed, apply it, *then* remember where we got to.
//!
//! The ordering in `sync_once` is the whole point of this file. A token
//! stored before the batch is applied is a change lost at the next crash;
//! stored after, a crash replays the batch, which is harmless because a sync
//! report gives the *current state* of each resource rather than a sequence
//! of edits, so applying it twice lands in the same place.
//!
//! Both seams are parameters rather than concrete types, so the Notion side
//! can be plugged into the handler later and faked in the tests now. None of
//! the tests below needs a server.

use std::future::Future;
use std::time::Duration;

use crate::ports::{Calendar, Error, Result, Store};
use crate::types::Change;

/// There is no `Store::clear_token`, and the empty string is already how
/// "I have nothing" is spelled on the wire: RFC 6578 has an empty
/// `<D:sync-token/>` mean a full resync, and caldav-rs reads it that way.
/// So clearing is storing this, and reading treats it as absent.
const NO_TOKEN: &str = "";

/// One pass. Returns how many changes were applied.
///
/// On `SyncTokenInvalid` the stored token is cleared and the pass is retried
/// from nothing, exactly once -- which is what the server is asking for when
/// it refuses a token. A second refusal with *no* token is not a stale token,
/// it is a broken collection or the wrong credentials, and retrying it
/// forever would hide that.
pub async fn sync_once<C, S, H, F>(
    calendar: &C,
    store: &S,
    collection: &str,
    handler: &H,
) -> Result<usize>
where
    C: Calendar + ?Sized,
    S: Store + ?Sized,
    H: Fn(&Change) -> F,
    F: Future<Output = Result<()>>,
{
    let mut token = store
        .token(collection)
        .await?
        .filter(|t| !t.trim().is_empty());

    loop {
        let batch = match calendar.sync(collection, token.as_deref()).await {
            Ok(batch) => batch,
            Err(Error::SyncTokenInvalid) if token.is_some() => {
                tracing::warn!(
                    %collection,
                    "the server refused our sync token; clearing it and resyncing from nothing"
                );
                // Cleared *before* the retry. If the process dies in the
                // middle of the resync, the next start must not pick the
                // rejected token back up and be refused again.
                store.set_token(collection, NO_TOKEN).await?;
                token = None;
                continue;
            }
            Err(e) => return Err(e),
        };

        let applied = batch.changes.len();
        for change in &batch.changes {
            // The first failure stops the pass with the token unmoved, so the
            // whole batch arrives again on the next one. Skipping ahead past
            // a change that did not apply is how a bridge loses an event and
            // never notices.
            handler(change).await?;
        }
        store.set_token(collection, &batch.next_token).await?;
        return Ok(applied);
    }
}

/// `sync_once` forever, on an interval.
///
/// A failed pass is logged and retried on the next tick rather than ending
/// the loop: the token did not move, so nothing was lost, and the usual
/// cause is the calendar being briefly unreachable.
///
/// One span per pass, created here rather than inside `sync_once` so that
/// the span covers a *pass* and not a *call*: `sync_once` retries itself once
/// when the server refuses the token, and two spans for one tick would make
/// the pass rate in Tempo disagree with the pass rate in Mimir.
///
/// The collection URI is on the span but not on any metric label. It is a
/// path that names a person's calendar; a span is bounded and queried by
/// hand, a label is forever and multiplies every series.
pub async fn run<C, S, H, F>(
    calendar: &C,
    store: &S,
    collection: &str,
    interval: Duration,
    handler: H,
) -> !
where
    C: Calendar + ?Sized,
    S: Store + ?Sized,
    H: Fn(&Change) -> F,
    F: Future<Output = Result<()>>,
{
    use tracing::Instrument;

    loop {
        let span = tracing::info_span!(
            "bridge.pass",
            direction = crate::metrics::CALENDAR_TO_NOTION,
            %collection,
            changes = tracing::field::Empty,
            "otel.status_code" = tracing::field::Empty,
        );
        let started = std::time::Instant::now();
        let outcome = async {
            let outcome = sync_once(calendar, store, collection, &handler).await;
            let span = tracing::Span::current();
            match &outcome {
                // `as i64`, deliberately. `tracing` has no `Value` impl
                // for `usize`, and tracing-opentelemetry 0.34 implements
                // `record_i64` but not `record_u64`, so anything else here
                // falls through to Debug and arrives as the string "3".
                Ok(n) => span.record("changes", *n as i64),
                Err(_) => span.record("otel.status_code", "ERROR"),
            };
            outcome
        }
        .instrument(span)
        .await;

        let applied = *outcome.as_ref().unwrap_or(&0) as u64;
        crate::metrics::pass(
            crate::metrics::CALENDAR_TO_NOTION,
            started.elapsed().as_secs_f64(),
            applied,
            outcome.is_ok(),
        );

        match outcome {
            Ok(0) => tracing::debug!(%collection, "nothing changed"),
            Ok(n) => tracing::info!(%collection, changes = n, "batch applied"),
            // Expected, not broken: the calendar was removed and this task
            // has not been told yet. INFO rather than ERROR, because an
            // alert on sync errors should not fire every time somebody
            // disconnects a database.
            Err(Error::CollectionGone) => {
                tracing::info!(%collection, "the calendar is gone; waiting to be stopped")
            }
            Err(e) => tracing::error!(%collection, error = %e, "sync failed; retrying"),
        }
        tokio::time::sleep(interval).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{ChangeKind, Link, NotionTarget, SyncBatch};
    use async_trait::async_trait;
    use std::sync::Mutex;

    /// Answers a scripted list of results, and records what token it was
    /// asked with each time.
    struct FakeCalendar {
        answers: Mutex<Vec<Result<SyncBatch>>>,
        asked_with: Mutex<Vec<Option<String>>>,
    }

    impl FakeCalendar {
        fn new(answers: Vec<Result<SyncBatch>>) -> Self {
            Self {
                answers: Mutex::new(answers),
                asked_with: Mutex::new(Vec::new()),
            }
        }
        fn asked_with(&self) -> Vec<Option<String>> {
            self.asked_with.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl Calendar for FakeCalendar {
        async fn get(&self, _href: &str) -> Result<Option<(String, String)>> {
            Ok(None)
        }
        async fn sync(&self, _collection: &str, token: Option<&str>) -> Result<SyncBatch> {
            self.asked_with
                .lock()
                .unwrap()
                .push(token.map(str::to_string));
            let mut answers = self.answers.lock().unwrap();
            if answers.is_empty() {
                return Err(Error::Protocol("the fake ran out of answers".into()));
            }
            answers.remove(0)
        }
        async fn put(&self, _href: &str, _ics: &str, _if_match: Option<&str>) -> Result<String> {
            unimplemented!("the loop does not write")
        }
        async fn delete(&self, _href: &str, _if_match: Option<&str>) -> Result<()> {
            unimplemented!("the loop does not write")
        }
    }

    /// Only the token half is real; the loop never touches the rest.
    #[derive(Default)]
    struct FakeStore {
        token: Mutex<Option<String>>,
        writes: Mutex<Vec<String>>,
    }

    impl FakeStore {
        fn with_token(token: &str) -> Self {
            Self {
                token: Mutex::new(Some(token.to_string())),
                writes: Mutex::new(Vec::new()),
            }
        }
        fn token_now(&self) -> Option<String> {
            self.token.lock().unwrap().clone()
        }
        fn writes(&self) -> Vec<String> {
            self.writes.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl Store for FakeStore {
        async fn token(&self, _collection: &str) -> Result<Option<String>> {
            Ok(self.token_now())
        }
        async fn set_token(&self, _collection: &str, token: &str) -> Result<()> {
            *self.token.lock().unwrap() = Some(token.to_string());
            self.writes.lock().unwrap().push(token.to_string());
            Ok(())
        }
        async fn link_by_href(&self, _calendar_uri: &str, _href: &str) -> Result<Option<Link>> {
            Ok(None)
        }
        async fn link_by_uid(&self, _calendar_uri: &str, _uid: &str) -> Result<Option<Link>> {
            Ok(None)
        }
        async fn put_link(&self, _link: &Link) -> Result<()> {
            Ok(())
        }
        async fn target(&self, _calendar_uri: &str) -> Result<Option<NotionTarget>> {
            Ok(None)
        }
        async fn set_target(&self, _calendar_uri: &str, _target: &NotionTarget) -> Result<()> {
            Ok(())
        }
    }

    fn change(href: &str) -> Change {
        Change {
            href: href.to_string(),
            kind: ChangeKind::Present {
                ics: "BEGIN:VCALENDAR\r\nEND:VCALENDAR\r\n".into(),
                etag: "\"abc\"".into(),
            },
        }
    }

    fn batch(hrefs: &[&str], token: &str) -> SyncBatch {
        SyncBatch {
            changes: hrefs.iter().map(|h| change(h)).collect(),
            next_token: token.to_string(),
        }
    }

    /// Records every change it was handed, and optionally refuses one of them.
    struct Handler {
        seen: Mutex<Vec<String>>,
        fail_on: Option<String>,
    }

    impl Handler {
        fn ok() -> Self {
            Self {
                seen: Mutex::new(Vec::new()),
                fail_on: None,
            }
        }
        fn failing_on(href: &str) -> Self {
            Self {
                seen: Mutex::new(Vec::new()),
                fail_on: Some(href.to_string()),
            }
        }
        fn seen(&self) -> Vec<String> {
            self.seen.lock().unwrap().clone()
        }
        /// `Fn(&Change) -> impl Future`, which is what `sync_once` takes. The
        /// href is copied out before the future, so the future borrows
        /// nothing from the change.
        fn as_fn(&self) -> impl Fn(&Change) -> std::future::Ready<Result<()>> + '_ {
            move |c: &Change| {
                self.seen.lock().unwrap().push(c.href.clone());
                let refuse = self.fail_on.as_deref() == Some(c.href.as_str());
                std::future::ready(if refuse {
                    Err(Error::Storage("Notion said no".into()))
                } else {
                    Ok(())
                })
            }
        }
    }

    #[tokio::test]
    async fn a_clean_pass_applies_every_change_then_stores_the_token() {
        let calendar = FakeCalendar::new(vec![Ok(batch(&["/c/a.ics", "/c/b.ics"], "sync/9"))]);
        let store = FakeStore::with_token("sync/8");
        let handler = Handler::ok();

        let n = sync_once(&calendar, &store, "/c/", &handler.as_fn())
            .await
            .expect("the pass succeeds");

        assert_eq!(n, 2);
        assert_eq!(handler.seen(), vec!["/c/a.ics", "/c/b.ics"]);
        assert_eq!(calendar.asked_with(), vec![Some("sync/8".to_string())]);
        assert_eq!(store.token_now().as_deref(), Some("sync/9"));
    }

    #[tokio::test]
    async fn the_token_does_not_move_when_a_change_fails_to_apply() {
        // The guarantee the whole ordering exists for. The first change
        // applies, the second does not, and the token stays where it was --
        // so the next pass sees both again and the first is simply reapplied.
        let calendar = FakeCalendar::new(vec![Ok(batch(&["/c/a.ics", "/c/b.ics"], "sync/9"))]);
        let store = FakeStore::with_token("sync/8");
        let handler = Handler::failing_on("/c/b.ics");

        let err = sync_once(&calendar, &store, "/c/", &handler.as_fn())
            .await
            .expect_err("a refused change fails the pass");

        assert!(matches!(err, Error::Storage(_)), "{err:?}");
        assert_eq!(handler.seen(), vec!["/c/a.ics", "/c/b.ics"]);
        assert_eq!(
            store.token_now().as_deref(),
            Some("sync/8"),
            "the token must not have moved"
        );
        assert!(
            store.writes().is_empty(),
            "nothing should have been written: {:?}",
            store.writes()
        );
    }

    #[tokio::test]
    async fn the_first_failure_stops_the_batch() {
        let calendar = FakeCalendar::new(vec![Ok(batch(
            &["/c/a.ics", "/c/b.ics", "/c/c.ics"],
            "sync/9",
        ))]);
        let store = FakeStore::with_token("sync/8");
        let handler = Handler::failing_on("/c/b.ics");

        sync_once(&calendar, &store, "/c/", &handler.as_fn())
            .await
            .expect_err("fails");

        // `/c/c.ics` was never attempted: applying changes past one that did
        // not land would leave the batch half-done and call it finished.
        assert_eq!(handler.seen(), vec!["/c/a.ics", "/c/b.ics"]);
    }

    #[tokio::test]
    async fn a_rejected_token_is_cleared_and_the_pass_resyncs_from_nothing() {
        let calendar = FakeCalendar::new(vec![
            Err(Error::SyncTokenInvalid),
            Ok(batch(&["/c/a.ics"], "sync/1")),
        ]);
        let store = FakeStore::with_token("urn:from-another-server");
        let handler = Handler::ok();

        let n = sync_once(&calendar, &store, "/c/", &handler.as_fn())
            .await
            .expect("the retry succeeds");

        assert_eq!(n, 1);
        assert_eq!(
            calendar.asked_with(),
            vec![Some("urn:from-another-server".to_string()), None],
            "the retry must carry no token at all"
        );
        // Cleared first, so a crash during the resync cannot resurrect the
        // rejected token, and then replaced by the fresh one.
        assert_eq!(
            store.writes(),
            vec![NO_TOKEN.to_string(), "sync/1".to_string()]
        );
        assert_eq!(store.token_now().as_deref(), Some("sync/1"));
    }

    #[tokio::test]
    async fn a_stored_empty_token_is_read_as_no_token() {
        // The other half of clearing: `Store` has no `clear`, so the empty
        // string is the cleared state and must not be sent as a token.
        let calendar = FakeCalendar::new(vec![Ok(batch(&[], "sync/1"))]);
        let store = FakeStore::with_token(NO_TOKEN);

        sync_once(&calendar, &store, "/c/", &Handler::ok().as_fn())
            .await
            .expect("syncs");

        assert_eq!(calendar.asked_with(), vec![None]);
    }

    #[tokio::test]
    async fn a_refusal_with_no_token_is_not_retried_forever() {
        // Refusing a request that carried nothing is not a stale token. It is
        // the wrong collection or the wrong credentials, and looping on it
        // would hide that behind a quiet, busy process.
        let calendar = FakeCalendar::new(vec![Err(Error::SyncTokenInvalid)]);
        let store = FakeStore::default();

        let err = sync_once(&calendar, &store, "/c/", &Handler::ok().as_fn())
            .await
            .expect_err("refused");

        assert!(matches!(err, Error::SyncTokenInvalid), "{err:?}");
        assert_eq!(calendar.asked_with(), vec![None]);
        assert!(store.writes().is_empty());
    }

    #[tokio::test]
    async fn an_empty_batch_still_advances_the_token() {
        // Nothing changed, but the server's counter moved past entries that
        // are no longer interesting. Not storing it means refetching them.
        let calendar = FakeCalendar::new(vec![Ok(batch(&[], "sync/12"))]);
        let store = FakeStore::with_token("sync/8");

        let n = sync_once(&calendar, &store, "/c/", &Handler::ok().as_fn())
            .await
            .expect("syncs");

        assert_eq!(n, 0);
        assert_eq!(store.token_now().as_deref(), Some("sync/12"));
    }

    #[tokio::test]
    async fn a_transport_failure_leaves_the_token_alone() {
        let calendar = FakeCalendar::new(vec![Err(Error::Transport("connection reset".into()))]);
        let store = FakeStore::with_token("sync/8");

        sync_once(&calendar, &store, "/c/", &Handler::ok().as_fn())
            .await
            .expect_err("fails");

        assert_eq!(store.token_now().as_deref(), Some("sync/8"));
        assert!(store.writes().is_empty());
    }

    #[tokio::test]
    async fn the_handler_sees_gone_changes_too() {
        let calendar = FakeCalendar::new(vec![Ok(SyncBatch {
            changes: vec![Change {
                href: "/c/dead.ics".into(),
                kind: ChangeKind::Gone,
            }],
            next_token: "sync/3".into(),
        })]);
        let store = FakeStore::default();
        let handler = Handler::ok();

        sync_once(&calendar, &store, "/c/", &handler.as_fn())
            .await
            .expect("syncs");

        assert_eq!(handler.seen(), vec!["/c/dead.ics"]);
    }
}
