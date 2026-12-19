//! Generic HTTP ticker poller with JSON-pointer mapping (exchange public tickers).

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use at_core::{Bar, Clock, HttpClient, InMemoryMarketData, MarketFeed, Quote};

use super::floor_to;
use crate::config::{JsonTickerConfig, TickerSymbol};
use crate::http_util::get_ok;
use crate::runtime::IngestRuntime;
use crate::text::{pointer, scalar_f64};

/// Polls one URL per symbol. The bar in progress always ends at the latest live price
/// observed at or before `now`, so it holds no future information.
/// Each poll writes a quote and folds the price into a
/// `bar_secs` bucket bar (open = first poll in the bucket, close = latest), because the
/// reasoning layer's "priced-in" check reads bars, not quotes.
pub struct JsonTickerFeed {
    id: String,
    interval: Duration,
    http: Arc<dyn HttpClient>,
    clock: Arc<dyn Clock>,
    bar_secs: i64,
    headers: Vec<(String, String)>,
    /// Secret values (token and secret headers), redacted from errors.
    secrets: Vec<String>,
    symbols: Vec<TickerSymbol>,
    bars: Mutex<BTreeMap<String, Bar>>,
}

fn check_pointer(sym: &str, name: &str, p: &str) -> anyhow::Result<()> {
    anyhow::ensure!(
        p.is_empty() || p.starts_with('/'),
        "json_ticker {sym}: {name} must be empty or start with '/'"
    );
    Ok(())
}

impl JsonTickerFeed {
    /// `token` is the already-resolved secret (from `token_env`), if any.
    pub fn new(
        cfg: &JsonTickerConfig,
        token: Option<String>,
        rt: &IngestRuntime,
    ) -> anyhow::Result<Self> {
        Self::with_secret_headers(cfg, token, Vec::new(), rt)
    }

    /// Like [`JsonTickerFeed::new`], plus already-resolved secret headers (from `header_envs`).
    pub fn with_secret_headers(
        cfg: &JsonTickerConfig,
        token: Option<String>,
        secret_headers: Vec<(String, String)>,
        rt: &IngestRuntime,
    ) -> anyhow::Result<Self> {
        anyhow::ensure!(
            !cfg.symbols.is_empty(),
            "json_ticker '{}': no symbols",
            cfg.id
        );
        let bar_secs = i64::try_from(cfg.bar_secs.unwrap_or(cfg.poll_secs))?;
        anyhow::ensure!(
            bar_secs > 0,
            "json_ticker '{}': bar_secs must be > 0",
            cfg.id
        );
        let mut names = std::collections::BTreeSet::new();
        for s in &cfg.symbols {
            anyhow::ensure!(
                names.insert(s.symbol.as_str()),
                "json_ticker '{}': duplicate symbol {}",
                cfg.id,
                s.symbol
            );
            anyhow::ensure!(
                !s.url.trim().is_empty(),
                "json_ticker {}: url is empty",
                s.symbol
            );
            anyhow::ensure!(
                s.scale.is_finite() && s.scale > 0.0,
                "json_ticker {}: scale must be a positive number",
                s.symbol
            );
            check_pointer(&s.symbol, "price_pointer", &s.price_pointer)?;
            for (n, p) in [
                ("bid_pointer", &s.bid_pointer),
                ("ask_pointer", &s.ask_pointer),
                ("volume_pointer", &s.volume_pointer),
                ("time_pointer", &s.time_pointer),
            ] {
                if let Some(p) = p {
                    check_pointer(&s.symbol, n, p)?;
                }
            }
        }
        let mut headers: Vec<(String, String)> = cfg
            .headers
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        let mut secrets: Vec<String> = Vec::new();
        if let Some(t) = &token {
            headers.push((cfg.auth_header.clone(), format!("{}{}", cfg.auth_prefix, t)));
            secrets.push(t.clone());
        }
        for (name, value) in secret_headers {
            secrets.push(value.clone());
            headers.push((name, value));
        }
        Ok(JsonTickerFeed {
            id: cfg.id.clone(),
            interval: Duration::from_secs(cfg.poll_secs.max(1)),
            http: rt.http.clone(),
            clock: rt.clock.clone(),
            bar_secs,
            headers,
            secrets,
            symbols: cfg.symbols.clone(),
            bars: Mutex::new(BTreeMap::new()),
        })
    }

    async fn poll_symbol(
        &self,
        ts: &TickerSymbol,
        sink: &InMemoryMarketData,
    ) -> anyhow::Result<usize> {
        let label = format!("{}/{}", self.id, ts.symbol);
        let secrets: Vec<&str> = self.secrets.iter().map(String::as_str).collect();
        let body = get_ok(self.http.as_ref(), &label, &ts.url, &self.headers, &secrets).await?;
        let json: serde_json::Value = serde_json::from_str(&body)
            .map_err(|e| anyhow::anyhow!("{label}: response is not valid JSON: {e}"))?;
        let num = |p: &Option<String>| {
            p.as_deref()
                .and_then(|p| pointer(&json, p))
                .and_then(scalar_f64)
                .map(|v| v * ts.scale)
        };
        let price = pointer(&json, &ts.price_pointer)
            .and_then(scalar_f64)
            .map(|v| v * ts.scale)
            .filter(|p| *p > 0.0)
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "{label}: price_pointer {:?} gave no positive number",
                    ts.price_pointer
                )
            })?;
        let now = self.clock.now();
        let at = ts
            .time_pointer
            .as_deref()
            .and_then(|p| pointer(&json, p))
            .and_then(|v| ts.time_format.parse(v))
            .unwrap_or(now)
            .min(now); // never stamp a quote later than the clock
                       // A crossed or non-positive book is untrustworthy: fall back to last-only.
        let (bid, ask) = match (num(&ts.bid_pointer), num(&ts.ask_pointer)) {
            (Some(b), Some(a)) if b > 0.0 && a >= b => (Some(b), Some(a)),
            (None, None) => (None, None),
            _ => {
                tracing::warn!(feed = %self.id, symbol = %ts.symbol, "ignoring missing/crossed bid-ask");
                (None, None)
            }
        };
        let volume = num(&ts.volume_pointer).filter(|v| *v >= 0.0).unwrap_or(0.0);

        // Bucket by the quote's own time, so a delayed feed builds bars at the real trade time
        // (for a live feed `at` is the poll time anyway).
        let start = floor_to(at, self.bar_secs);
        let bar = {
            let mut bars = self.bars.lock().unwrap_or_else(|p| p.into_inner());
            if bars.get(&ts.symbol).is_some_and(|b| start < b.start) {
                // An out-of-order (older) quote: keep the newer bar and quote.
                return Ok(0);
            }
            let bar = match bars.get(&ts.symbol) {
                Some(b) if b.start == start => Bar {
                    high: b.high.max(price),
                    low: b.low.min(price),
                    close: price,
                    volume,
                    ..b.clone()
                },
                _ => Bar {
                    symbol: ts.symbol.clone(),
                    start,
                    open: price,
                    high: price,
                    low: price,
                    close: price,
                    volume,
                },
            };
            bars.insert(ts.symbol.clone(), bar.clone());
            bar
        };
        sink.push_bar(bar);
        sink.update_quote(Quote {
            symbol: ts.symbol.clone(),
            bid,
            ask,
            last: price,
            at,
        });
        Ok(2)
    }
}

#[async_trait]
impl MarketFeed for JsonTickerFeed {
    fn id(&self) -> &str {
        &self.id
    }

    fn poll_interval(&self) -> Duration {
        self.interval
    }

    /// Per-symbol failures are logged and skipped; the poll errors only if *every* symbol failed.
    async fn poll(&self, sink: &InMemoryMarketData) -> anyhow::Result<usize> {
        let mut written = 0usize;
        let mut first_err: Option<anyhow::Error> = None;
        let mut failures = 0usize;
        for ts in &self.symbols {
            match self.poll_symbol(ts, sink).await {
                Ok(n) => written += n,
                Err(e) => {
                    tracing::warn!(feed = %self.id, symbol = %ts.symbol, error = %e, "ticker poll failed");
                    failures += 1;
                    first_err.get_or_insert(e);
                }
            }
        }
        match first_err {
            Some(e) if failures == self.symbols.len() => {
                Err(e.context(format!("{}: all {failures} symbols failed", self.id)))
            }
            _ => Ok(written),
        }
    }
}
