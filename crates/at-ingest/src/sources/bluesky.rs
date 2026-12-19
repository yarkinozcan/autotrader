//! Bluesky accounts through the public AppView API (`app.bsky.feed.getAuthorFeed`).
//!
//! No account or key is needed. Each account becomes its own source id (`<id>:<handle>`), so
//! credibility is configured and learned per account. Reposts are skipped by default: an account
//! is judged on what it writes, not on what it shares.

use std::time::Duration;

use async_trait::async_trait;
use at_core::{RawItem, Source};
use chrono::DateTime;
use serde_json::Value;

use super::common::{meta, Candidate, SourceCore};
use crate::config::BlueskyConfig;
use crate::runtime::IngestRuntime;

pub struct BlueskySource {
    core: SourceCore,
    base_url: String,
    accounts: Vec<String>,
    limit: u32,
    include_reposts: bool,
}

/// A handle is a domain name: letters, digits, '-' and dots.
fn valid_handle(h: &str) -> bool {
    h.contains('.')
        && !h.starts_with('.')
        && !h.ends_with('.')
        && h.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '.')
}

impl BlueskySource {
    pub fn new(cfg: &BlueskyConfig, rt: &IngestRuntime) -> anyhow::Result<Self> {
        anyhow::ensure!(
            !cfg.accounts.is_empty(),
            "bluesky '{}': accounts is empty",
            cfg.id
        );
        let mut accounts = Vec::new();
        for a in &cfg.accounts {
            let h = a.trim().trim_start_matches('@').to_ascii_lowercase();
            anyhow::ensure!(
                valid_handle(&h),
                "bluesky '{}': invalid handle {a:?}",
                cfg.id
            );
            accounts.push(h);
        }
        anyhow::ensure!(
            (1..=100).contains(&cfg.limit),
            "bluesky '{}': limit must be in 1..=100",
            cfg.id
        );
        Ok(BlueskySource {
            core: SourceCore::new(&cfg.id, cfg.source_kind, cfg.poll_secs, rt),
            base_url: cfg.base_url.trim_end_matches('/').to_string(),
            accounts,
            limit: cfg.limit,
            include_reposts: cfg.include_reposts,
        })
    }

    fn candidates(&self, handle: &str, json: &Value) -> anyhow::Result<Vec<Candidate>> {
        let feed = json.get("feed").and_then(Value::as_array).ok_or_else(|| {
            anyhow::anyhow!("{}/{handle}: response has no feed array", self.core.id)
        })?;
        let mut out = Vec::new();
        for entry in feed {
            if entry.get("reason").is_some() && !self.include_reposts {
                continue; // a repost
            }
            let Some(post) = entry.get("post") else {
                continue;
            };
            let Some(uri) = post.get("uri").and_then(Value::as_str) else {
                continue;
            };
            let record = post.get("record").unwrap_or(&Value::Null);
            let text = record
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            if text.trim().is_empty() {
                continue; // image-only post
            }
            let author = post
                .pointer("/author/handle")
                .and_then(Value::as_str)
                .unwrap_or(handle)
                .to_ascii_lowercase();
            // at://did/app.bsky.feed.post/<rkey> -> https://bsky.app/profile/<handle>/post/<rkey>
            let url = uri
                .rsplit('/')
                .next()
                .filter(|k| !k.is_empty())
                .map(|rkey| format!("https://bsky.app/profile/{author}/post/{rkey}"));
            let published_at = record
                .get("createdAt")
                .and_then(Value::as_str)
                .and_then(|t| DateTime::parse_from_rfc3339(t).ok())
                .map(|t| t.with_timezone(&chrono::Utc));
            let lang = record
                .get("langs")
                .and_then(Value::as_array)
                .and_then(|l| l.first())
                .and_then(Value::as_str)
                .map(String::from);
            out.push(Candidate {
                key: uri.to_string(),
                title: String::new(), // the first line of the text becomes the title
                body: text,
                url,
                published_at,
                author: Some(author.clone()),
                lang,
                channel: Some(author),
                metadata: meta("bluesky"),
            });
        }
        Ok(out)
    }
}

#[async_trait]
impl Source for BlueskySource {
    fn id(&self) -> &str {
        &self.core.id
    }

    fn poll_interval(&self) -> Duration {
        self.core.interval
    }

    /// One request per account. A failing account is logged and skipped; the poll fails only if
    /// every account failed.
    async fn poll(&self) -> anyhow::Result<Vec<RawItem>> {
        let mut cands = Vec::new();
        let mut first_err = None;
        let mut failures = 0;
        for handle in &self.accounts {
            let url = format!(
                "{}/xrpc/app.bsky.feed.getAuthorFeed?actor={handle}&limit={}&filter=posts_no_replies",
                self.base_url, self.limit
            );
            match self
                .core
                .fetch_json(&url, &[], &[])
                .await
                .and_then(|j| self.candidates(handle, &j))
            {
                Ok(c) => cands.extend(c),
                Err(e) => {
                    tracing::warn!(source = %self.core.id, account = %handle, error = %format!("{e:#}"), "bluesky account failed");
                    failures += 1;
                    first_err.get_or_insert(e);
                }
            }
        }
        if failures == self.accounts.len() {
            if let Some(e) = first_err {
                return Err(e.context(format!("{}: every account failed", self.core.id)));
            }
        }
        Ok(self.core.finish(cands))
    }
}

#[cfg(test)]
mod tests {
    use super::valid_handle;

    #[test]
    fn handles() {
        assert!(valid_handle("someone.bsky.social"));
        assert!(valid_handle("news.example.com"));
        assert!(!valid_handle("someone"));
        assert!(!valid_handle("bad handle.bsky.social"));
        assert!(!valid_handle("x.bsky.social/../y"));
    }
}
