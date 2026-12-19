//! Generic RSS / Atom source (central banks, news sites, research blogs) via `feed-rs`.

use anyhow::Context;
use async_trait::async_trait;
use at_core::{RawItem, Source};
use std::time::Duration;

use super::common::{meta, Candidate, SourceCore};
use crate::config::RssConfig;
use crate::runtime::IngestRuntime;

/// Polls one RSS or Atom document.
pub struct RssSource {
    core: SourceCore,
    url: String,
    lang: Option<String>,
}

impl RssSource {
    /// Build from config. Fails if the URL is empty.
    pub fn new(cfg: &RssConfig, rt: &IngestRuntime) -> anyhow::Result<Self> {
        anyhow::ensure!(
            !cfg.url.trim().is_empty(),
            "rss source '{}': url is empty",
            cfg.id
        );
        Ok(RssSource {
            core: SourceCore::new(&cfg.id, cfg.source_kind, cfg.poll_secs, rt),
            url: cfg.url.clone(),
            lang: cfg.lang.clone(),
        })
    }
}

/// Convert parsed feed entries to candidates, in document order.
pub(crate) fn entries_to_candidates(feed: &feed_rs::model::Feed, adapter: &str) -> Vec<Candidate> {
    feed.entries
        .iter()
        .map(|e| {
            let summary = e.summary.as_ref().map(|t| t.content.as_str()).unwrap_or("");
            let content = e
                .content
                .as_ref()
                .and_then(|c| c.body.as_deref())
                .unwrap_or("");
            let body = if content.len() > summary.len() {
                content
            } else {
                summary
            };
            let url = e.links.first().map(|l| l.href.clone());
            let key = if !e.id.trim().is_empty() {
                e.id.clone()
            } else {
                url.clone().unwrap_or_default()
            };
            let mut metadata = meta(adapter);
            let cats: Vec<&str> = e.categories.iter().map(|c| c.term.as_str()).collect();
            if !cats.is_empty() {
                metadata.insert("categories".into(), cats.join(","));
            }
            Candidate {
                key,
                title: e
                    .title
                    .as_ref()
                    .map(|t| t.content.clone())
                    .unwrap_or_default(),
                body: body.to_string(),
                url,
                published_at: e.published.as_ref().or(e.updated.as_ref()).and_then(|z| {
                    let ts = z.timestamp();
                    chrono::DateTime::from_timestamp(
                        ts.as_second(),
                        u32::try_from(ts.subsec_nanosecond()).unwrap_or(0),
                    )
                }),
                author: e.authors.iter().find_map(|a| a.name.clone()),
                lang: None,
                channel: None,
                metadata,
            }
        })
        .collect()
}

#[async_trait]
impl Source for RssSource {
    fn id(&self) -> &str {
        &self.core.id
    }

    fn poll_interval(&self) -> Duration {
        self.core.interval
    }

    async fn poll(&self) -> anyhow::Result<Vec<RawItem>> {
        let body = self.core.fetch(&self.url, &[], &[]).await?;
        let feed = feed_rs::parser::parse(body.as_bytes())
            .with_context(|| format!("{}: not a valid RSS/Atom document", self.core.id))?;
        let mut cands = entries_to_candidates(&feed, "rss");
        for c in &mut cands {
            c.lang = self.lang.clone();
        }
        Ok(self.core.finish(cands))
    }
}
