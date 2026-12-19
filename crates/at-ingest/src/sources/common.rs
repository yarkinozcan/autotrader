//! Machinery shared by the polling sources: HTTP fetch with redaction, dedup,
//! normalisation, ordering and `RawItem` construction.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Context;
use at_core::{new_id, Clock, HttpClient, RawItem, SourceKind, Timestamp};

use crate::runtime::IngestRuntime;
use crate::seen::SeenSet;
use crate::text::{self, MAX_TITLE_CHARS};

/// `RawItem::metadata` key holding the item's dedup key.
pub const DEDUP_KEY: &str = "dedup_key";

/// An item as extracted by an adapter, before normalisation and dedup.
#[derive(Debug, Default, Clone)]
pub struct Candidate {
    /// Stable dedup key (guid, url, post id). Empty = derive from content.
    pub key: String,
    pub title: String,
    pub body: String,
    pub url: Option<String>,
    pub published_at: Option<Timestamp>,
    pub author: Option<String>,
    pub lang: Option<String>,
    /// Appended to the config id as `<id>:<channel>` for multi-author sources.
    pub channel: Option<String>,
    pub metadata: BTreeMap<String, String>,
}

/// State common to every source adapter.
pub struct SourceCore {
    pub id: String,
    pub kind: SourceKind,
    pub interval: Duration,
    http: Arc<dyn HttpClient>,
    clock: Arc<dyn Clock>,
    seen: Mutex<SeenSet>,
    max_body_chars: usize,
    max_item_age: Option<chrono::Duration>,
}

impl SourceCore {
    pub fn new(id: &str, kind: SourceKind, poll_secs: u64, rt: &IngestRuntime) -> Self {
        SourceCore {
            id: id.to_string(),
            kind,
            interval: Duration::from_secs(poll_secs.max(1)),
            http: rt.http.clone(),
            clock: rt.clock.clone(),
            seen: Mutex::new({
                let mut seen = SeenSet::new(rt.seen_capacity);
                for key in rt.seen_seed.get(id).into_iter().flatten() {
                    seen.insert(key);
                }
                seen
            }),
            max_body_chars: rt.max_body_chars,
            max_item_age: rt.max_item_age,
        }
    }

    pub fn now(&self) -> Timestamp {
        self.clock.now()
    }

    /// GET `url` and return the body of a 2xx response; see [`crate::http_util::get_ok`].
    pub async fn fetch(
        &self,
        url: &str,
        headers: &[(String, String)],
        secrets: &[&str],
    ) -> anyhow::Result<String> {
        crate::http_util::get_ok(self.http.as_ref(), &self.id, url, headers, secrets).await
    }

    /// Like [`fetch`](Self::fetch) but parses the body as JSON.
    pub async fn fetch_json(
        &self,
        url: &str,
        headers: &[(String, String)],
        secrets: &[&str],
    ) -> anyhow::Result<serde_json::Value> {
        let body = self.fetch(url, headers, secrets).await?;
        serde_json::from_str(&body)
            .with_context(|| format!("{}: response is not valid JSON", self.id))
    }

    /// Normalise, dedup, age-filter and order candidates, then build `RawItem`s.
    ///
    /// Output is sorted oldest-first by publication time (items without one count as
    /// "now"); the sort is stable, so equal timestamps keep upstream order.
    pub fn finish(&self, candidates: Vec<Candidate>) -> Vec<RawItem> {
        let now = self.clock.now();
        let mut seen = self.seen.lock().unwrap_or_else(|p| p.into_inner());
        let mut out: Vec<RawItem> = Vec::new();
        for c in candidates {
            let mut title = text::clean(&c.title, MAX_TITLE_CHARS);
            let body = text::clean(&c.body, self.max_body_chars);
            if title.is_empty() && body.is_empty() {
                tracing::debug!(source = %self.id, "dropping item with no text");
                continue;
            }
            if title.is_empty() {
                title = text::truncate_chars(&body, 140).trim_end().to_string();
            }
            let key = if c.key.trim().is_empty() {
                text::content_key(&title, &body)
            } else {
                c.key.clone()
            };
            if !seen.insert(&key) {
                continue;
            }
            if let (Some(max_age), Some(p)) = (self.max_item_age, c.published_at) {
                if p < now - max_age {
                    tracing::debug!(source = %self.id, "dropping item older than max_item_age_secs");
                    continue;
                }
            }
            let source_id = match c
                .channel
                .as_deref()
                .map(sanitize_channel)
                .filter(|s| !s.is_empty())
            {
                Some(ch) => format!("{}:{}", self.id, ch),
                None => self.id.clone(),
            };
            // Keep the dedup key with the item, so the next start can mark it as seen.
            let mut metadata = c.metadata;
            metadata.insert(DEDUP_KEY.to_string(), key);
            out.push(RawItem {
                id: new_id(),
                source_id,
                source_kind: self.kind,
                received_at: now,
                published_at: c.published_at,
                title,
                body,
                url: c
                    .url
                    .map(|u| u.trim().to_string())
                    .filter(|u| !u.is_empty()),
                author: c
                    .author
                    .map(|a| text::clean(&a, 200))
                    .filter(|a| !a.is_empty()),
                lang: c.lang,
                metadata,
            });
        }
        out.sort_by_key(|i| i.published_at.unwrap_or(i.received_at));
        out
    }
}

/// Channel names become part of `source_id`: no whitespace, no `:`.
fn sanitize_channel(ch: &str) -> String {
    ch.trim()
        .chars()
        .map(|c| {
            if c.is_whitespace() || c == ':' {
                '_'
            } else {
                c
            }
        })
        .collect()
}

/// Build a one-element metadata map tagging the adapter type.
pub fn meta(kind: &str) -> BTreeMap<String, String> {
    BTreeMap::from([("adapter".to_string(), kind.to_string())])
}
