//! Generic JSON poller with JSON-pointer field mapping. Use it for KAP, Finnhub, or any
//! vendor feed whose documented response shape you can describe with pointers.

use std::time::Duration;

use async_trait::async_trait;
use at_core::{RawItem, Source};
use serde_json::Value;

use super::common::{meta, Candidate, SourceCore};
use crate::config::JsonApiConfig;
use crate::runtime::IngestRuntime;
use crate::text::{pointer, scalar_string};

/// Maps each element of a JSON array to a `RawItem`.
pub struct JsonApiSource {
    core: SourceCore,
    cfg: JsonApiConfig,
    token: Option<String>,
}

fn check_pointer(name: &str, p: &str) -> anyhow::Result<()> {
    anyhow::ensure!(
        p.is_empty() || p.starts_with('/'),
        "json_api pointer {name} must be empty or start with '/': {p:?}"
    );
    Ok(())
}

impl JsonApiSource {
    /// `token` is the already-resolved secret (from `token_env`), if any.
    /// Fails on empty URL/title pointer or malformed pointers.
    pub fn new(
        cfg: &JsonApiConfig,
        token: Option<String>,
        rt: &IngestRuntime,
    ) -> anyhow::Result<Self> {
        anyhow::ensure!(
            !cfg.url.trim().is_empty(),
            "json_api '{}': url is empty",
            cfg.id
        );
        anyhow::ensure!(
            !cfg.title_pointer.is_empty(),
            "json_api '{}': title_pointer is required",
            cfg.id
        );
        check_pointer("items_pointer", &cfg.items_pointer)?;
        check_pointer("title_pointer", &cfg.title_pointer)?;
        for (n, p) in [
            ("id_pointer", &cfg.id_pointer),
            ("body_pointer", &cfg.body_pointer),
            ("time_pointer", &cfg.time_pointer),
            ("url_pointer", &cfg.url_pointer),
            ("author_pointer", &cfg.author_pointer),
        ] {
            if let Some(p) = p {
                check_pointer(n, p)?;
            }
        }
        Ok(JsonApiSource {
            core: SourceCore::new(&cfg.id, cfg.source_kind, cfg.poll_secs, rt),
            cfg: cfg.clone(),
            token,
        })
    }

    fn headers(&self) -> Vec<(String, String)> {
        let mut h: Vec<(String, String)> = self
            .cfg
            .headers
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        if let Some(t) = &self.token {
            h.push((
                self.cfg.auth_header.clone(),
                format!("{}{}", self.cfg.auth_prefix, t),
            ));
        }
        h
    }
}

fn field(item: &Value, ptr: &Option<String>) -> Option<String> {
    ptr.as_deref()
        .and_then(|p| pointer(item, p))
        .and_then(scalar_string)
}

#[async_trait]
impl Source for JsonApiSource {
    fn id(&self) -> &str {
        &self.core.id
    }

    fn poll_interval(&self) -> Duration {
        self.core.interval
    }

    async fn poll(&self) -> anyhow::Result<Vec<RawItem>> {
        let secrets: Vec<&str> = self.token.iter().map(String::as_str).collect();
        let json = self
            .core
            .fetch_json(&self.cfg.url, &self.headers(), &secrets)
            .await?;
        let items = pointer(&json, &self.cfg.items_pointer)
            .and_then(Value::as_array)
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "{}: items_pointer {:?} does not resolve to an array (upstream schema changed?)",
                    self.core.id,
                    self.cfg.items_pointer
                )
            })?;
        let mut cands = Vec::with_capacity(items.len());
        let mut skipped = 0usize;
        for item in items {
            let Some(title) = pointer(item, &self.cfg.title_pointer).and_then(scalar_string) else {
                skipped += 1;
                continue;
            };
            let url = field(item, &self.cfg.url_pointer);
            let key = field(item, &self.cfg.id_pointer)
                .or_else(|| url.clone())
                .unwrap_or_default();
            cands.push(Candidate {
                key,
                title,
                body: field(item, &self.cfg.body_pointer).unwrap_or_default(),
                url,
                published_at: self
                    .cfg
                    .time_pointer
                    .as_deref()
                    .and_then(|p| pointer(item, p))
                    .and_then(|v| self.cfg.time_format.parse(v)),
                author: field(item, &self.cfg.author_pointer),
                lang: self.cfg.lang.clone(),
                channel: None,
                metadata: meta("json_api"),
            });
        }
        if skipped > 0 {
            tracing::warn!(source = %self.core.id, skipped, "items without a title at title_pointer were skipped");
        }
        Ok(self.core.finish(cands))
    }
}
