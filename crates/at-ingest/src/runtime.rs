//! Injected dependencies and shared limits handed to every adapter.

use std::sync::Arc;

use at_core::{Clock, HttpClient};

use crate::config::IngestConfig;

/// Everything an adapter needs besides its own config: HTTP, time and global limits.
#[derive(Clone)]
pub struct IngestRuntime {
    pub http: Arc<dyn HttpClient>,
    pub clock: Arc<dyn Clock>,
    pub max_body_chars: usize,
    pub seen_capacity: usize,
    pub max_item_age: Option<chrono::Duration>,
    pub user_agent: String,
    /// Dedup keys already handled before a restart, by source id. Each source starts with these
    /// marked as seen, so a restart does not re-emit items that are still in the feeds.
    pub seen_seed: Arc<std::collections::BTreeMap<String, Vec<String>>>,
}

impl IngestRuntime {
    /// Build from the injected services and the global `[ingest]` limits.
    pub fn new(http: Arc<dyn HttpClient>, clock: Arc<dyn Clock>, cfg: &IngestConfig) -> Self {
        IngestRuntime {
            http,
            clock,
            max_body_chars: cfg.max_body_chars,
            seen_capacity: cfg.seen_capacity,
            max_item_age: cfg
                .max_item_age_secs
                .and_then(|s| i64::try_from(s).ok())
                .and_then(chrono::Duration::try_seconds),
            user_agent: cfg.user_agent.clone(),
            seen_seed: Arc::default(),
        }
    }

    /// Start every source with these keys already marked as seen (see `seen_seed`).
    pub fn with_seen_seed(mut self, seed: std::collections::BTreeMap<String, Vec<String>>) -> Self {
        self.seen_seed = Arc::new(seed);
        self
    }
}
