//! X API v2 recent search (`GET /2/tweets/search/recent`) with `since_id` tracking.

use std::collections::BTreeMap;
use std::sync::Mutex;
use std::time::Duration;

use async_trait::async_trait;
use at_core::{RawItem, Source};
use serde_json::Value;

use super::common::{meta, Candidate, SourceCore};
use crate::config::XRecentSearchConfig;
use crate::runtime::IngestRuntime;
use crate::text::{scalar_string, url_encode, TimeFormat};

/// Polls recent posts matching a query; the author's username becomes the source-id suffix.
pub struct XRecentSearchSource {
    core: SourceCore,
    base_url: String,
    query: String,
    max_results: u32,
    token: String,
    since_id: Mutex<Option<u64>>,
}

impl XRecentSearchSource {
    /// `token` is the already-resolved bearer token. `max_results` is clamped to 10..=100.
    pub fn new(
        cfg: &XRecentSearchConfig,
        token: String,
        rt: &IngestRuntime,
    ) -> anyhow::Result<Self> {
        anyhow::ensure!(
            !cfg.query.trim().is_empty(),
            "x_recent_search '{}': query is empty",
            cfg.id
        );
        anyhow::ensure!(
            !token.trim().is_empty(),
            "x_recent_search '{}': empty bearer token",
            cfg.id
        );
        Ok(XRecentSearchSource {
            core: SourceCore::new(&cfg.id, cfg.source_kind, cfg.poll_secs, rt),
            base_url: cfg.base_url.clone(),
            query: cfg.query.trim().to_string(),
            max_results: cfg.max_results.clamp(10, 100),
            token,
            since_id: Mutex::new(None),
        })
    }
}

#[async_trait]
impl Source for XRecentSearchSource {
    fn id(&self) -> &str {
        &self.core.id
    }

    fn poll_interval(&self) -> Duration {
        self.core.interval
    }

    async fn poll(&self) -> anyhow::Result<Vec<RawItem>> {
        let since = *self.since_id.lock().unwrap_or_else(|p| p.into_inner());
        let mut url = format!(
            "{}?query={}&max_results={}&tweet.fields=created_at,author_id,lang&expansions=author_id&user.fields=username",
            self.base_url,
            url_encode(&self.query),
            self.max_results
        );
        if let Some(s) = since {
            url.push_str(&format!("&since_id={s}"));
        }
        let headers = [(
            "Authorization".to_string(),
            format!("Bearer {}", self.token),
        )];
        let json = self
            .core
            .fetch_json(&url, &headers, &[self.token.as_str()])
            .await?;
        if let Some(errors) = json.get("errors").and_then(Value::as_array) {
            if json.get("data").is_none() && !errors.is_empty() {
                anyhow::bail!(
                    "{}: X API returned errors: {}",
                    self.core.id,
                    Value::Array(errors.clone())
                );
            }
        }
        let users: BTreeMap<String, String> = json
            .pointer("/includes/users")
            .and_then(Value::as_array)
            .map(|us| {
                us.iter()
                    .filter_map(|u| {
                        Some((
                            scalar_string(u.get("id")?)?,
                            scalar_string(u.get("username")?)?,
                        ))
                    })
                    .collect()
            })
            .unwrap_or_default();

        let mut newest = since;
        let mut cands = Vec::new();
        for t in json
            .get("data")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[])
        {
            let Some(id) = t.get("id").and_then(scalar_string) else {
                continue;
            };
            if let Ok(n) = id.parse::<u64>() {
                newest = Some(newest.map_or(n, |m| m.max(n)));
            }
            let Some(text) = t.get("text").and_then(Value::as_str) else {
                continue;
            };
            let author_id = t.get("author_id").and_then(scalar_string);
            let username = author_id.as_ref().and_then(|a| users.get(a)).cloned();
            let handle = username.clone().or_else(|| author_id.clone());
            cands.push(Candidate {
                key: id.clone(),
                title: String::new(),
                body: text.to_string(),
                url: username
                    .as_ref()
                    .map(|u| format!("https://x.com/{u}/status/{id}")),
                published_at: t
                    .get("created_at")
                    .and_then(|v| TimeFormat::Rfc3339.parse(v)),
                author: handle.clone(),
                lang: t
                    .get("lang")
                    .and_then(Value::as_str)
                    .filter(|l| *l != "und")
                    .map(str::to_string),
                channel: handle,
                metadata: meta("x_recent_search"),
            });
        }
        // `meta.newest_id` is authoritative when present.
        if let Some(n) = json
            .pointer("/meta/newest_id")
            .and_then(scalar_string)
            .and_then(|s| s.parse::<u64>().ok())
        {
            newest = Some(newest.map_or(n, |m| m.max(n)));
        }
        let items = self.core.finish(cands);
        *self.since_id.lock().unwrap_or_else(|p| p.into_inner()) = newest;
        Ok(items)
    }
}
