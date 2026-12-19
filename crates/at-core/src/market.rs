//! Market data access. Feeds (in at-ingest) push into `InMemoryMarketData`;
//! every other layer reads through the `MarketData` trait.

use std::collections::BTreeMap;
use std::sync::RwLock;

use serde::{Deserialize, Serialize};

use crate::models::Timestamp;
use crate::universe::Venue;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Quote {
    pub symbol: String,
    pub bid: Option<f64>,
    pub ask: Option<f64>,
    pub last: f64,
    pub at: Timestamp,
}

impl Quote {
    /// Mid if both sides exist, else last.
    pub fn mid(&self) -> f64 {
        match (self.bid, self.ask) {
            (Some(b), Some(a)) if b > 0.0 && a > 0.0 => (a + b) / 2.0,
            _ => self.last,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Bar {
    pub symbol: String,
    /// Bar open time.
    pub start: Timestamp,
    pub open: f64,
    pub high: f64,
    pub low: f64,
    pub close: f64,
    pub volume: f64,
}

pub trait MarketData: Send + Sync {
    /// Latest quote, if any.
    fn quote(&self, symbol: &str) -> Option<Quote>;
    /// Bars with `from <= start <= to`, ascending.
    fn bars(&self, symbol: &str, from: Timestamp, to: Timestamp) -> Vec<Bar>;
    /// Last price known at `at`, without look-ahead: the close of the latest bar that had
    /// ENDED by `at`, or the open of a bar still in progress at `at`.
    fn price_at(&self, symbol: &str, at: Timestamp) -> Option<f64>;
}

/// Thread-safe in-memory store. Used in production as the cache feeds write to,
/// and in tests as the fake.
#[derive(Debug, Default)]
pub struct InMemoryMarketData {
    quotes: RwLock<BTreeMap<String, Quote>>,
    bars: RwLock<BTreeMap<String, Vec<Bar>>>,
}

impl InMemoryMarketData {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn update_quote(&self, q: Quote) {
        self.quotes
            .write()
            .expect("md poisoned")
            .insert(q.symbol.clone(), q);
    }

    /// Insert a bar keeping per-symbol bars sorted by start; replaces a bar with the same start.
    pub fn push_bar(&self, bar: Bar) {
        let mut g = self.bars.write().expect("md poisoned");
        let v = g.entry(bar.symbol.clone()).or_default();
        match v.binary_search_by(|b| b.start.cmp(&bar.start)) {
            Ok(i) => v[i] = bar,
            Err(i) => v.insert(i, bar),
        }
    }

    /// Convenience for tests: set a quote with last = bid = ask = price.
    pub fn set_price(&self, symbol: &str, price: f64, at: Timestamp) {
        self.update_quote(Quote {
            symbol: symbol.to_string(),
            bid: Some(price),
            ask: Some(price),
            last: price,
            at,
        });
    }

    pub fn symbols(&self) -> Vec<String> {
        self.quotes
            .read()
            .expect("md poisoned")
            .keys()
            .cloned()
            .collect()
    }
}

impl MarketData for InMemoryMarketData {
    fn quote(&self, symbol: &str) -> Option<Quote> {
        self.quotes
            .read()
            .expect("md poisoned")
            .get(symbol)
            .cloned()
    }

    fn bars(&self, symbol: &str, from: Timestamp, to: Timestamp) -> Vec<Bar> {
        let g = self.bars.read().expect("md poisoned");
        g.get(symbol)
            .map(|v| {
                v.iter()
                    .filter(|b| b.start >= from && b.start <= to)
                    .cloned()
                    .collect()
            })
            .unwrap_or_default()
    }

    fn price_at(&self, symbol: &str, at: Timestamp) -> Option<f64> {
        let g = self.bars.read().expect("md poisoned");
        let v = g.get(symbol)?;
        let idx = v.partition_point(|b| b.start <= at);
        if idx == 0 {
            return None;
        }
        let bar = &v[idx - 1];
        // Bars carry no end time. Infer the bar length as the smallest gap among the last few
        // bars (overnight and weekend gaps are longer than one bar, never shorter).
        let len = v[..idx]
            .windows(2)
            .rev()
            .take(3)
            .map(|w| w[1].start - w[0].start)
            .filter(|d| *d > chrono::Duration::zero())
            .min();
        match len {
            Some(d) if bar.start + d <= at => Some(bar.close),
            // In progress, or a lone bar of unknown length: only its open is known.
            _ => Some(bar.open),
        }
    }
}

/// Convert an amount in `currency` to `base` using the FX quote "<CURRENCY><BASE>" (e.g. "USDTRY").
pub fn to_base(md: &dyn MarketData, amount: f64, currency: &str, base: &str) -> Option<f64> {
    if currency.eq_ignore_ascii_case(base) {
        return Some(amount);
    }
    let pair = format!("{}{}", currency.to_uppercase(), base.to_uppercase());
    md.quote(&pair)
        .map(|q| amount * q.mid())
        .filter(|v| v.is_finite())
}

/// Trading-hours oracle. Implemented by at-exec::StandardCalendar.
pub trait MarketCalendar: Send + Sync {
    /// Whether orders on `venue` can execute at `at`.
    fn is_open(&self, venue: Venue, at: Timestamp) -> bool;
    /// `at` itself if open, else the next time the venue opens.
    fn next_open(&self, venue: Venue, at: Timestamp) -> Timestamp;
    /// Same-day order cut-off for venues that have one (TEFAS 13:30 Istanbul), for the trading day containing `at`.
    fn order_cutoff(&self, venue: Venue, at: Timestamp) -> Option<Timestamp>;
}
