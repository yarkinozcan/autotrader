//! Reddit `r/<sub>/new.json` source.

use std::time::Duration;

use async_trait::async_trait;
use at_core::{RawItem, Source};
use serde_json::Value;

use super::common::{meta, Candidate, SourceCore};
use crate::config::RedditConfig;
use crate::runtime::IngestRuntime;
use crate::text::{from_unix_seconds, scalar_string};

/// Polls one or more subreddits (`r/a+b`) in a single request. The subreddit becomes the
/// source-id suffix, so credibility is learned per community, not per throwaway account.
pub struct RedditSource {
    core: SourceCore,
    url: String,
    base_url: String,
    user_agent: String,
}

impl RedditSource {
    /// Fails on an empty or syntactically invalid subreddit list.
    pub fn new(cfg: &RedditConfig, rt: &IngestRuntime) -> anyhow::Result<Self> {
        anyhow::ensure!(
            !cfg.subreddits.is_empty(),
            "reddit '{}': subreddits is empty",
            cfg.id
        );
        for s in &cfg.subreddits {
            anyhow::ensure!(
                !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'),
                "reddit '{}': invalid subreddit name {s:?}",
                cfg.id
            );
        }
        anyhow::ensure!(
            (1..=100).contains(&cfg.limit),
            "reddit '{}': limit must be in 1..=100",
            cfg.id
        );
        let base_url = cfg.base_url.trim_end_matches('/').to_string();
        Ok(RedditSource {
            core: SourceCore::new(&cfg.id, cfg.source_kind, cfg.poll_secs, rt),
            url: format!(
                "{}/r/{}/new.json?limit={}&raw_json=1",
                base_url,
                cfg.subreddits.join("+"),
                cfg.limit
            ),
            base_url,
            user_agent: cfg
                .user_agent
                .clone()
                .unwrap_or_else(|| rt.user_agent.clone()),
        })
    }
}

#[async_trait]
impl Source for RedditSource {
    fn id(&self) -> &str {
        &self.core.id
    }

    fn poll_interval(&self) -> Duration {
        self.core.interval
    }

    async fn poll(&self) -> anyhow::Result<Vec<RawItem>> {
        let headers = [("User-Agent".to_string(), self.user_agent.clone())];
        let json = self.core.fetch_json(&self.url, &headers, &[]).await?;
        let children = json
            .pointer("/data/children")
            .and_then(Value::as_array)
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "{}: reddit listing has no data.children array",
                    self.core.id
                )
            })?;
        let mut cands = Vec::new();
        for ch in children {
            let Some(d) = ch.get("data") else { continue };
            let s = |k: &str| d.get(k).and_then(Value::as_str).unwrap_or("").to_string();
            let name = d
                .get("name")
                .and_then(scalar_string)
                .or_else(|| d.get("id").and_then(scalar_string));
            let Some(key) = name else { continue };
            let subreddit = s("subreddit");
            let permalink = s("permalink");
            let url = if permalink.starts_with('/') {
                Some(format!("{}{}", self.base_url, permalink))
            } else {
                Some(s("url")).filter(|u| !u.is_empty())
            };
            cands.push(Candidate {
                key,
                title: s("title"),
                body: s("selftext"),
                url,
                published_at: d
                    .get("created_utc")
                    .and_then(Value::as_f64)
                    .and_then(from_unix_seconds),
                author: Some(s("author")).filter(|a| !a.is_empty() && a != "[deleted]"),
                lang: None,
                channel: Some(subreddit).filter(|c| !c.is_empty()),
                metadata: meta("reddit"),
            });
        }
        Ok(self.core.finish(cands))
    }
}
