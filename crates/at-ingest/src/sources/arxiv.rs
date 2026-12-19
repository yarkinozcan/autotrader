//! arXiv Atom API source. Always `SourceKind::Research`.

use std::sync::LazyLock;
use std::time::Duration;

use anyhow::Context;
use async_trait::async_trait;
use at_core::{RawItem, Source, SourceKind};
use regex::Regex;

use super::common::SourceCore;
use super::rss::entries_to_candidates;
use crate::config::ArxivConfig;
use crate::runtime::IngestRuntime;
use crate::text::url_encode;

static VERSION_SUFFIX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"v[0-9]+$").expect("static regex"));

/// Polls `export.arxiv.org` newest-first for a configured query.
pub struct ArxivSource {
    core: SourceCore,
    url: String,
}

impl ArxivSource {
    /// Build from config. Fails on an empty query or zero `max_results`.
    pub fn new(cfg: &ArxivConfig, rt: &IngestRuntime) -> anyhow::Result<Self> {
        anyhow::ensure!(
            !cfg.search_query.trim().is_empty(),
            "arxiv source '{}': search_query is empty",
            cfg.id
        );
        anyhow::ensure!(
            cfg.max_results > 0,
            "arxiv source '{}': max_results must be > 0",
            cfg.id
        );
        let url = format!(
            "{}?search_query={}&sortBy=submittedDate&sortOrder=descending&max_results={}",
            cfg.base_url,
            url_encode(cfg.search_query.trim()),
            cfg.max_results
        );
        Ok(ArxivSource {
            core: SourceCore::new(&cfg.id, SourceKind::Research, cfg.poll_secs, rt),
            url,
        })
    }
}

#[async_trait]
impl Source for ArxivSource {
    fn id(&self) -> &str {
        &self.core.id
    }

    fn poll_interval(&self) -> Duration {
        self.core.interval
    }

    async fn poll(&self) -> anyhow::Result<Vec<RawItem>> {
        let body = self.core.fetch(&self.url, &[], &[]).await?;
        let feed = feed_rs::parser::parse(body.as_bytes())
            .with_context(|| format!("{}: not a valid Atom document", self.core.id))?;
        let mut cands = entries_to_candidates(&feed, "arxiv");
        for (c, e) in cands.iter_mut().zip(feed.entries.iter()) {
            // A revised paper (…v2) must not be re-emitted as a new item.
            c.key = VERSION_SUFFIX.replace(&c.key, "").into_owned();
            c.lang = Some("en".into());
            let names: Vec<&str> = e.authors.iter().filter_map(|a| a.name.as_deref()).collect();
            c.author = match names.as_slice() {
                [] => None,
                [one] => Some((*one).to_string()),
                [first, ..] => Some(format!("{first} et al.")),
            };
        }
        Ok(self.core.finish(cands))
    }
}
