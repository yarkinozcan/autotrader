#![allow(dead_code)]

use std::sync::Arc;

use at_core::testkit::t0;
use at_core::{CannedHttp, HttpResponse, MarketFeed, SimClock, Source};
use at_ingest::{build_feeds_with_env, build_sources_with_env, IngestConfig};

pub fn fixture(name: &str) -> String {
    let path = format!("{}/tests/fixtures/{name}", env!("CARGO_MANIFEST_DIR"));
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("fixture {path}: {e}"))
}

pub fn fixture_path(name: &str) -> String {
    format!("{}/tests/fixtures/{name}", env!("CARGO_MANIFEST_DIR"))
}

pub fn no_env(_: &str) -> Option<String> {
    None
}

pub struct World {
    pub http: Arc<CannedHttp>,
    pub clock: Arc<SimClock>,
}

impl World {
    pub fn new() -> Self {
        World {
            http: Arc::new(CannedHttp::new()),
            clock: Arc::new(SimClock::new(t0())),
        }
    }

    pub fn push(&self, prefix: &str, fixture_name: &str) {
        self.http
            .push(prefix, HttpResponse::ok(fixture(fixture_name)));
    }

    /// Parse a TOML snippet containing `[[ingest.sources]]` entries and build the sources.
    pub fn sources(
        &self,
        toml: &str,
        env: &dyn Fn(&str) -> Option<String>,
    ) -> anyhow::Result<Vec<Arc<dyn Source>>> {
        let cfg = IngestConfig::from_toml_str(toml)?;
        build_sources_with_env(&cfg, self.http.clone(), self.clock.clone(), env)
    }

    pub fn source(&self, toml: &str) -> Arc<dyn Source> {
        let mut v = self
            .sources(toml, &|_| Some("secret-token".to_string()))
            .expect("build source");
        assert_eq!(v.len(), 1);
        v.remove(0)
    }

    pub fn feeds(
        &self,
        toml: &str,
        env: &dyn Fn(&str) -> Option<String>,
    ) -> anyhow::Result<Vec<Arc<dyn MarketFeed>>> {
        let cfg = IngestConfig::from_toml_str(toml)?;
        build_feeds_with_env(&cfg, self.http.clone(), self.clock.clone(), env)
    }

    pub fn feed(&self, toml: &str) -> Arc<dyn MarketFeed> {
        let mut v = self
            .feeds(toml, &|_| Some("secret-token".to_string()))
            .expect("build feed");
        assert_eq!(v.len(), 1);
        v.remove(0)
    }
}
