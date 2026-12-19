//! CSV bar replay: `symbol,start,open,high,low,close,volume` (start = RFC 3339).
//!
//! No look-ahead: a bar starting at 07:00 of an hourly series contains the 08:00 close.
//! It is pushed to the cache (and its close becomes the quote) only once
//! `start + duration <= now`. While it is in progress the quote shows its open, which is
//! known at `start`. So neither quotes nor bars ever carry information from after `now`.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Context;
use async_trait::async_trait;
use at_core::{Bar, Clock, InMemoryMarketData, MarketFeed, Timestamp};
use chrono::{DateTime, Duration as ChronoDuration};

use super::{check_spread, quote_around};
use crate::config::{QuoteTime, ReplayCsvConfig};
use crate::runtime::IngestRuntime;

/// Duration used for a symbol with a single bar when none is configured.
const FALLBACK_BAR_SECS: i64 = 3600;

struct SymbolBars {
    bars: Vec<Bar>,
    duration: ChronoDuration,
}

#[derive(Default)]
struct SymbolState {
    /// Index of the first bar not yet released.
    next: usize,
    /// Price and information time of the last quote written (BarEnd change detection).
    last_quote: Option<(f64, Timestamp)>,
}

/// Replays recorded bars as the injected clock advances.
pub struct ReplayCsvFeed {
    id: String,
    interval: Duration,
    clock: Arc<dyn Clock>,
    half_spread_bps: f64,
    quote_time: QuoteTime,
    symbols: BTreeMap<String, SymbolBars>,
    state: Mutex<BTreeMap<String, SymbolState>>,
}

impl ReplayCsvFeed {
    /// Parse CSV text. The header row is optional; blank lines and `#` comments are
    /// ignored. Fields are comma-separated (optionally double-quoted, no embedded commas).
    /// Prices must be finite and positive with `low <= open,close <= high`; volume must be
    /// finite and >= 0. Any violation is an error naming the line.
    ///
    /// `bar_secs` = bar duration; `None` infers it per symbol as the minimum positive gap
    /// between consecutive bar starts (robust to overnight/weekend gaps), falling back to
    /// 3600 s with a warning for a single-bar symbol.
    pub fn from_csv(
        id: &str,
        poll_secs: u64,
        content: &str,
        half_spread_bps: f64,
        quote_time: QuoteTime,
        bar_secs: Option<u64>,
        rt: &IngestRuntime,
    ) -> anyhow::Result<Self> {
        check_spread(id, half_spread_bps)?;
        if let Some(b) = bar_secs {
            anyhow::ensure!(
                b > 0 && i64::try_from(b).is_ok(),
                "replay_csv '{id}': bar_secs must be > 0"
            );
        }
        let mut all = Vec::new();
        for (n, line) in content.lines().enumerate() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let f: Vec<&str> = line
                .split(',')
                .map(|c| c.trim().trim_matches('"').trim())
                .collect();
            if all.is_empty() && f.first().is_some_and(|h| h.eq_ignore_ascii_case("symbol")) {
                continue;
            }
            all.push(parse_row(&f).with_context(|| format!("replay_csv '{id}': line {}", n + 1))?);
        }
        let mut symbols: BTreeMap<String, SymbolBars> = BTreeMap::new();
        for bar in all {
            symbols
                .entry(bar.symbol.clone())
                .or_insert_with(|| SymbolBars {
                    bars: Vec::new(),
                    duration: ChronoDuration::zero(),
                })
                .bars
                .push(bar);
        }
        for (sym, sb) in symbols.iter_mut() {
            sb.bars.sort_by_key(|b| b.start);
            sb.bars.dedup_by_key(|b| b.start); // duplicate starts: first row wins
            let secs = match bar_secs {
                Some(b) => i64::try_from(b)?,
                None => sb
                    .bars
                    .windows(2)
                    .map(|w| (w[1].start - w[0].start).num_seconds())
                    .filter(|g| *g > 0)
                    .min()
                    .unwrap_or_else(|| {
                        tracing::warn!(feed = id, symbol = %sym, "single bar: assuming {FALLBACK_BAR_SECS}s duration");
                        FALLBACK_BAR_SECS
                    }),
            };
            sb.duration = ChronoDuration::seconds(secs);
        }
        Ok(ReplayCsvFeed {
            id: id.to_string(),
            interval: Duration::from_secs(poll_secs.max(1)),
            clock: rt.clock.clone(),
            half_spread_bps,
            quote_time,
            symbols,
            state: Mutex::new(BTreeMap::new()),
        })
    }

    /// Build from config, reading `cfg.path`.
    pub fn from_config(cfg: &ReplayCsvConfig, rt: &IngestRuntime) -> anyhow::Result<Self> {
        let content = std::fs::read_to_string(&cfg.path)
            .with_context(|| format!("replay_csv '{}': cannot read {}", cfg.id, cfg.path))?;
        Self::from_csv(
            &cfg.id,
            cfg.poll_secs,
            &content,
            cfg.half_spread_bps,
            cfg.quote_time,
            cfg.bar_secs,
            rt,
        )
    }

    /// Total bars loaded.
    pub fn len(&self) -> usize {
        self.symbols.values().map(|s| s.bars.len()).sum()
    }

    /// True if no bars were loaded.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Bar duration in effect for `symbol` (configured or inferred).
    pub fn bar_duration(&self, symbol: &str) -> Option<ChronoDuration> {
        self.symbols.get(symbol).map(|s| s.duration)
    }
}

fn parse_row(f: &[&str]) -> anyhow::Result<Bar> {
    anyhow::ensure!(
        f.len() == 7,
        "expected 7 columns (symbol,start,open,high,low,close,volume), got {}",
        f.len()
    );
    anyhow::ensure!(!f[0].is_empty(), "empty symbol");
    let start = DateTime::parse_from_rfc3339(f[1])
        .with_context(|| format!("bad start time {:?}", f[1]))?
        .to_utc();
    let num = |i: usize, name: &str| -> anyhow::Result<f64> {
        let v: f64 = f[i]
            .parse()
            .with_context(|| format!("bad {name} {:?}", f[i]))?;
        anyhow::ensure!(v.is_finite(), "{name} is not finite");
        Ok(v)
    };
    let (open, high, low, close, volume) = (
        num(2, "open")?,
        num(3, "high")?,
        num(4, "low")?,
        num(5, "close")?,
        num(6, "volume")?,
    );
    anyhow::ensure!(
        open > 0.0 && high > 0.0 && low > 0.0 && close > 0.0,
        "prices must be > 0"
    );
    anyhow::ensure!(
        low <= open && low <= close && high >= open && high >= close && low <= high,
        "inconsistent OHLC (need low <= open,close <= high)"
    );
    anyhow::ensure!(volume >= 0.0, "volume must be >= 0");
    Ok(Bar {
        symbol: f[0].to_string(),
        start,
        open,
        high,
        low,
        close,
        volume,
    })
}

#[async_trait]
impl MarketFeed for ReplayCsvFeed {
    fn id(&self) -> &str {
        &self.id
    }

    fn poll_interval(&self) -> Duration {
        self.interval
    }

    async fn poll(&self, sink: &InMemoryMarketData) -> anyhow::Result<usize> {
        let now = self.clock.now();
        let mut states = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let mut written = 0usize;
        for (symbol, sb) in &self.symbols {
            let st = states.entry(symbol.clone()).or_default();
            // Release every bar that has ended.
            while let Some(bar) = sb.bars.get(st.next) {
                if bar.start + sb.duration > now {
                    break;
                }
                sink.push_bar(bar.clone());
                written += 1;
                st.next += 1;
            }
            // Best price knowable at `now`: the open of the bar in progress, else the last close.
            let known: Option<(f64, Timestamp)> = match sb.bars.get(st.next) {
                Some(cur) if cur.start <= now => Some((cur.open, cur.start)),
                _ => st
                    .next
                    .checked_sub(1)
                    .and_then(|i| sb.bars.get(i))
                    .map(|b| (b.close, b.start + sb.duration)),
            };
            let Some((price, known_at)) = known else {
                continue;
            };
            let (write, at) = match self.quote_time {
                QuoteTime::Poll => (true, now),
                QuoteTime::BarEnd => (st.last_quote != Some((price, known_at)), known_at),
            };
            if write {
                sink.update_quote(quote_around(symbol, price, self.half_spread_bps, at));
                written += 1;
            }
            st.last_quote = Some((price, known_at));
        }
        Ok(written)
    }
}
