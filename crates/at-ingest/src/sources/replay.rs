//! JSONL replay source: emits recorded items as the injected clock reaches their timestamp.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Context;
use async_trait::async_trait;
use at_core::{new_id, Clock, RawItem, Source, SourceKind, Timestamp};
use serde::Deserialize;

use crate::runtime::IngestRuntime;
use crate::text::{self, MAX_TITLE_CHARS};

/// One line of a replay file.
#[derive(Debug, Clone, Deserialize)]
struct Record {
    source_id: String,
    source_kind: SourceKind,
    at: Timestamp,
    title: String,
    #[serde(default)]
    body: String,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    author: Option<String>,
    #[serde(default)]
    lang: Option<String>,
    #[serde(default)]
    metadata: BTreeMap<String, String>,
}

/// Replays a pre-recorded stream. `poll()` returns the records with `at <= clock.now()`
/// that have not been emitted yet, oldest first, with `received_at = at` so replays are
/// independent of when the poll actually ran. A cursor (not a seen-set) guarantees each
/// record is emitted exactly once.
pub struct ReplayJsonlSource {
    id: String,
    interval: Duration,
    clock: Arc<dyn Clock>,
    max_body_chars: usize,
    records: Vec<Record>,
    cursor: Mutex<usize>,
}

impl ReplayJsonlSource {
    /// Parse JSONL text. Blank lines and lines starting with `#` are ignored. Any malformed
    /// line is an error naming its line number (a replay must never silently lose data).
    pub fn from_jsonl(
        id: &str,
        poll_secs: u64,
        content: &str,
        rt: &IngestRuntime,
    ) -> anyhow::Result<Self> {
        let mut records: Vec<Record> = Vec::new();
        for (n, line) in content.lines().enumerate() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let rec: Record = serde_json::from_str(line).with_context(|| {
                format!("replay_jsonl '{id}': line {} is not a valid record", n + 1)
            })?;
            anyhow::ensure!(
                !rec.source_id.trim().is_empty(),
                "replay_jsonl '{id}': line {} has an empty source_id",
                n + 1
            );
            records.push(rec);
        }
        // Stable sort: equal timestamps keep file order.
        records.sort_by_key(|r| r.at);
        Ok(ReplayJsonlSource {
            id: id.to_string(),
            interval: Duration::from_secs(poll_secs.max(1)),
            clock: rt.clock.clone(),
            max_body_chars: rt.max_body_chars,
            records,
            cursor: Mutex::new(0),
        })
    }

    /// Read `path` and parse it with [`from_jsonl`](Self::from_jsonl).
    pub fn from_file(
        id: &str,
        poll_secs: u64,
        path: &str,
        rt: &IngestRuntime,
    ) -> anyhow::Result<Self> {
        let content = std::fs::read_to_string(path)
            .with_context(|| format!("replay_jsonl '{id}': cannot read {path}"))?;
        Self::from_jsonl(id, poll_secs, &content, rt)
    }

    /// Total records loaded.
    pub fn len(&self) -> usize {
        self.records.len()
    }

    /// True if the file held no records.
    pub fn is_empty(&self) -> bool {
        self.records.is_empty()
    }
}

#[async_trait]
impl Source for ReplayJsonlSource {
    fn id(&self) -> &str {
        &self.id
    }

    fn poll_interval(&self) -> Duration {
        self.interval
    }

    async fn poll(&self) -> anyhow::Result<Vec<RawItem>> {
        let now = self.clock.now();
        let mut cursor = self.cursor.lock().unwrap_or_else(|p| p.into_inner());
        let mut out = Vec::new();
        while let Some(r) = self.records.get(*cursor) {
            if r.at > now {
                break;
            }
            *cursor += 1;
            let title = text::clean(&r.title, MAX_TITLE_CHARS);
            let body = text::clean(&r.body, self.max_body_chars);
            if title.is_empty() && body.is_empty() {
                continue;
            }
            let mut metadata = r.metadata.clone();
            metadata
                .entry("adapter".into())
                .or_insert_with(|| "replay_jsonl".into());
            out.push(RawItem {
                id: new_id(),
                source_id: r.source_id.clone(),
                source_kind: r.source_kind,
                received_at: r.at,
                published_at: Some(r.at),
                title,
                body,
                url: r.url.clone(),
                author: r.author.clone(),
                lang: r.lang.clone(),
                metadata,
            });
        }
        Ok(out)
    }
}
