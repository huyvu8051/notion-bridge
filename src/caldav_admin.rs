//! Reading a principal's CalDAV password out of caldav-rs.
//!
//! The bridge used to read `account.caldav_password` straight from the
//! portal's database. That column is gone: caldav-rs now stores the password
//! as the password rather than a digest of it, so it can answer for it
//! itself, and the portal's `0008_password_lives_in_caldav` dropped its copy
//! rather than leave a second one to drift.
//!
//! The bridge was not changed at the same time, so for a while it selected a
//! column that no longer existed, failed every re-read, kept whatever links
//! it had in memory, and 401ed against credentials that had since been
//! rotated. Two services sharing one database and only one of them migrated.
//!
//! This reaches the provisioning listener, which has no Ingress and is
//! in-cluster only -- the same port and the same bearer token the portal
//! uses.

use crate::ports::{Error, Result};
use std::collections::HashMap;

pub struct CaldavAdmin {
    base_url: String,
    token: String,
    http: reqwest::Client,
}

#[derive(serde::Deserialize)]
struct PasswordBody {
    password: String,
}

impl CaldavAdmin {
    /// `None` unless both variables are set. Half-configured is the state
    /// that produces a bridge which starts, finds no credentials and syncs
    /// nothing, while every log line says it is running.
    pub fn from_env() -> Option<Self> {
        let base_url = std::env::var("CALDAV_ADMIN_URL")
            .ok()
            .filter(|s| !s.is_empty())?;
        let token = std::env::var("CALDAV_ADMIN_TOKEN")
            .ok()
            .filter(|s| !s.is_empty())?;
        Some(Self {
            base_url: base_url.trim_end_matches('/').to_string(),
            token,
            http: reqwest::Client::builder()
                // A hung provisioning call would hang the whole link re-read,
                // and the supervisor's next pass behind it.
                .timeout(std::time::Duration::from_secs(10))
                .build()
                .ok()?,
        })
    }

    /// 404 is not an error: an account that signed in but never opened its
    /// page has no principal yet, and a link under it is simply not ready.
    async fn password(&self, username: &str) -> Result<Option<String>> {
        let url = format!("{}/admin/principals/{username}/password", self.base_url);
        let res = self
            .http
            .get(&url)
            .bearer_auth(&self.token)
            .send()
            .await
            .map_err(|e| Error::Transport(e.to_string()))?;
        if res.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !res.status().is_success() {
            return Err(Error::Protocol(format!(
                "reading {username}'s password: HTTP {}",
                res.status()
            )));
        }
        let body: PasswordBody = res
            .json()
            .await
            .map_err(|e| Error::Protocol(format!("reading {username}'s password: {e}")))?;
        Ok(Some(body.password))
    }

    /// One call per distinct username, not per link.
    ///
    /// Several links share one account -- one person, several Notion
    /// databases -- and the re-read runs on a timer, so the naive version
    /// multiplies both.
    ///
    /// A username that fails is omitted rather than failing the batch: one
    /// unreachable principal should cost its own links, not everyone's.
    pub async fn passwords(&self, usernames: &[String]) -> HashMap<String, String> {
        let mut out = HashMap::new();
        let mut seen = std::collections::HashSet::new();
        for u in usernames {
            if !seen.insert(u.clone()) {
                continue;
            }
            match self.password(u).await {
                Ok(Some(p)) => {
                    out.insert(u.clone(), p);
                }
                Ok(None) => {
                    tracing::debug!(username = %u, "no principal yet; its links are skipped")
                }
                Err(e) => {
                    tracing::warn!(username = %u, error = %e, "could not read a password")
                }
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// A listener that answers `replies.len()` requests and records the path
    /// of each. Over a real socket, like the CalDAV client's tests: it is the
    /// reqwest wiring -- bearer header, status mapping, JSON shape -- that
    /// this is here to exercise, and describing it proves nothing.
    async fn serve(replies: Vec<(u16, &'static str)>) -> (String, Arc<Mutex<Vec<String>>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        tokio::spawn(async move {
            for (code, body) in replies {
                let Ok((mut sock, _)) = listener.accept().await else {
                    return;
                };
                let mut buf = [0u8; 2048];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let head = String::from_utf8_lossy(&buf[..n]).to_string();
                // The bearer token travels on every call; a client that
                // dropped it would still pass a test that only checked paths.
                assert!(
                    head.contains("authorization: Bearer t0ken")
                        || head.contains("Authorization: Bearer t0ken"),
                    "no bearer token: {head}"
                );
                if let Some(line) = head.lines().next() {
                    log.lock().unwrap().push(line.to_string());
                }
                let res = format!(
                    "HTTP/1.1 {code} X\r\ncontent-type: application/json\r\n\
                     content-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(res.as_bytes()).await;
                let _ = sock.shutdown().await;
            }
        });
        (format!("http://{addr}"), seen)
    }

    fn client(base_url: String) -> CaldavAdmin {
        CaldavAdmin {
            base_url,
            token: "t0ken".into(),
            http: reqwest::Client::new(),
        }
    }

    #[tokio::test]
    async fn a_password_comes_back_for_each_username() {
        let (url, seen) = serve(vec![
            (200, r#"{"password":"alpha"}"#),
            (200, r#"{"password":"beta"}"#),
        ])
        .await;
        let got = client(url).passwords(&["u11".into(), "u9".into()]).await;
        assert_eq!(got.get("u11").map(String::as_str), Some("alpha"));
        assert_eq!(got.get("u9").map(String::as_str), Some("beta"));
        let paths = seen.lock().unwrap().clone();
        assert!(
            paths[0].contains("/admin/principals/u11/password"),
            "{paths:?}"
        );
    }

    #[tokio::test]
    async fn one_request_per_distinct_username() {
        // Several links share one account -- one person, several Notion
        // databases -- and this runs on a 60s timer. Per-link requests would
        // multiply both, quietly.
        // Three replies queued for one distinct username. Queuing one and
        // counting one proves nothing: the extra calls would fail at the
        // socket instead, be swallowed as errors, and leave the count at one
        // anyway. This test passed against a build with the dedupe removed
        // until the queue was made deep enough to serve the duplicates.
        let (url, seen) = serve(vec![
            (200, r#"{"password":"alpha"}"#),
            (200, r#"{"password":"alpha"}"#),
            (200, r#"{"password":"alpha"}"#),
        ])
        .await;
        let got = client(url)
            .passwords(&["u11".into(), "u11".into(), "u11".into()])
            .await;
        assert_eq!(got.len(), 1);
        assert_eq!(seen.lock().unwrap().len(), 1, "asked more than once");
    }

    #[tokio::test]
    async fn a_missing_principal_is_omitted_not_blank() {
        // The failure this replaces: a link carried forward with an empty
        // password 401s every thirty seconds and buries the real errors.
        let (url, _) = serve(vec![(404, "{}")]).await;
        assert!(client(url).passwords(&["ghost".into()]).await.is_empty());
    }

    #[tokio::test]
    async fn one_unreachable_principal_does_not_cost_the_others() {
        // The 500 carries a *well-formed* body on purpose. With `{}` the
        // status check can be deleted entirely and this still passes, because
        // the JSON decode fails instead -- so it would be testing serde, not
        // the status handling it claims to test.
        let (url, _) = serve(vec![
            (500, r#"{"password":"must-not-be-used"}"#),
            (200, r#"{"password":"beta"}"#),
        ])
        .await;
        let got = client(url).passwords(&["broken".into(), "u9".into()]).await;
        assert_eq!(got.len(), 1, "a 500 body was taken as a password: {got:?}");
        assert_eq!(got.get("u9").map(String::as_str), Some("beta"));
    }

    #[tokio::test]
    async fn a_body_without_a_password_field_is_not_an_empty_password() {
        let (url, _) = serve(vec![(200, r#"{"username":"u11"}"#)]).await;
        assert!(client(url).passwords(&["u11".into()]).await.is_empty());
    }
}
