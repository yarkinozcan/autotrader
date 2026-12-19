//! Layer 1 market data feeds (`at_core::MarketFeed` implementations).

pub mod json_ticker;
pub mod replay_csv;
pub mod simulated;

pub use json_ticker::JsonTickerFeed;
pub use replay_csv::ReplayCsvFeed;
pub use simulated::SimulatedFeed;

use at_core::{Quote, Timestamp};

/// Quote around `close` with a symmetric half spread given in basis points.
pub(crate) fn quote_around(symbol: &str, close: f64, half_spread_bps: f64, at: Timestamp) -> Quote {
    let h = half_spread_bps / 10_000.0;
    Quote {
        symbol: symbol.to_string(),
        bid: Some(close * (1.0 - h)),
        ask: Some(close * (1.0 + h)),
        last: close,
        at,
    }
}

/// Validate a half-spread in basis points.
pub(crate) fn check_spread(id: &str, bps: f64) -> anyhow::Result<()> {
    anyhow::ensure!(
        bps.is_finite() && (0.0..5_000.0).contains(&bps),
        "feed '{id}': half_spread_bps must be in [0, 5000)"
    );
    Ok(())
}

/// Start of the `bucket_secs`-aligned bucket containing `t`.
pub(crate) fn floor_to(t: Timestamp, bucket_secs: i64) -> Timestamp {
    let secs = t.timestamp().div_euclid(bucket_secs) * bucket_secs;
    chrono::DateTime::from_timestamp(secs, 0).unwrap_or(t)
}
