//! Quantitative "is it already priced in?" check. No LLM involved.
//!
//! `move = now / price_at(first_seen) - 1`; the share of the expected move already realised in the
//! signal's direction is `clamp(move * sign / expected_move, 0, 1)`. The z-score scales the move by
//! the asset's pre-event daily volatility over the elapsed time (at least one hour).

use std::collections::BTreeMap;

use at_core::{Direction, MarketData, PricedInCheck, Timestamp};
use chrono::{Duration, NaiveDate};

/// Inputs of one check.
pub struct PricedInParams<'a> {
    /// Market data source.
    pub md: &'a dyn MarketData,
    /// Asset symbol.
    pub symbol: &'a str,
    /// Direction of the proposed trade.
    pub direction: Direction,
    /// Expected absolute move as a fraction (> 0).
    pub expected_move: f64,
    /// When the event was first seen.
    pub first_seen: Timestamp,
    /// Current time.
    pub now: Timestamp,
    /// Volatility used when bars are insufficient.
    pub default_daily_vol: f64,
    /// Days of bars before `first_seen` used for the volatility estimate.
    pub vol_lookback_days: u32,
}

/// Sample standard deviation of daily log returns over `lookback_days` ending at `until`.
///
/// Bars are collapsed to the last close per UTC date, so any bar granularity works. Needs at
/// least five returns; returns `None` for insufficient or degenerate (zero-variance) data.
pub fn daily_vol(
    md: &dyn MarketData,
    symbol: &str,
    until: Timestamp,
    lookback_days: u32,
) -> Option<f64> {
    let from = until - Duration::days(i64::from(lookback_days));
    let mut closes: BTreeMap<NaiveDate, f64> = BTreeMap::new();
    for b in md.bars(symbol, from, until) {
        if b.close.is_finite() && b.close > 0.0 {
            closes.insert(b.start.date_naive(), b.close);
        }
    }
    let values: Vec<f64> = closes.into_values().collect();
    let returns: Vec<f64> = values.windows(2).map(|w| (w[1] / w[0]).ln()).collect();
    if returns.len() < 5 {
        return None;
    }
    let n = returns.len() as f64;
    let mean = returns.iter().sum::<f64>() / n;
    let var = returns.iter().map(|r| (r - mean).powi(2)).sum::<f64>() / (n - 1.0);
    let sd = var.sqrt();
    (sd.is_finite() && sd > 1e-6).then_some(sd)
}

/// Run the check. Missing prices yield `priced_in_fraction = 0` with empty fields (no information
/// is treated as "not priced in"; the risk layer's staleness checks cover missing quotes).
pub fn check(p: &PricedInParams<'_>) -> PricedInCheck {
    let reference =
        p.md.price_at(p.symbol, p.first_seen)
            .filter(|v| v.is_finite() && *v > 0.0);
    let now_price =
        p.md.quote(p.symbol)
            .map(|q| q.mid())
            .filter(|v| v.is_finite() && *v > 0.0);
    let (Some(reference), Some(now_price)) = (reference, now_price) else {
        return PricedInCheck {
            reference_price: reference,
            price_now: now_price,
            move_since_first_seen: None,
            abnormal_z: None,
            priced_in_fraction: 0.0,
        };
    };
    let mv = now_price / reference - 1.0;
    let signed = mv * p.direction.sign();
    let fraction = if p.expected_move > 0.0 {
        (signed / p.expected_move).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let vol =
        daily_vol(p.md, p.symbol, p.first_seen, p.vol_lookback_days).unwrap_or(p.default_daily_vol);
    let elapsed_days = ((p.now - p.first_seen).num_seconds() as f64 / 86_400.0).max(1.0 / 24.0);
    let z = mv / (vol * elapsed_days.sqrt());
    PricedInCheck {
        reference_price: Some(reference),
        price_now: Some(now_price),
        move_since_first_seen: Some(mv),
        abnormal_z: z.is_finite().then_some(z),
        priced_in_fraction: fraction,
    }
}

#[cfg(test)]
mod tests {
    use at_core::testkit::t0;
    use at_core::{Bar, InMemoryMarketData};

    use super::*;

    fn params<'a>(md: &'a InMemoryMarketData, dir: Direction, expected: f64) -> PricedInParams<'a> {
        PricedInParams {
            md,
            symbol: "X",
            direction: dir,
            expected_move: expected,
            first_seen: t0(),
            now: t0() + Duration::hours(2),
            default_daily_vol: 0.02,
            vol_lookback_days: 30,
        }
    }

    fn bar(day_offset: i64, close: f64) -> Bar {
        Bar {
            symbol: "X".into(),
            start: t0() - Duration::days(day_offset),
            open: close,
            high: close,
            low: close,
            close,
            volume: 1.0,
        }
    }

    #[test]
    fn fraction_and_direction() {
        let md = InMemoryMarketData::new();
        md.push_bar(bar(0, 100.0));
        md.set_price("X", 98.0, t0() + Duration::hours(2));
        // bearish, expected -5%, realised -2% => 0.4
        let c = check(&params(&md, Direction::Bearish, 0.05));
        assert!((c.priced_in_fraction - 0.4).abs() < 1e-9);
        assert!((c.move_since_first_seen.unwrap() + 0.02).abs() < 1e-9);
        // bullish: the move went the other way => 0
        assert_eq!(
            check(&params(&md, Direction::Bullish, 0.05)).priced_in_fraction,
            0.0
        );
        // overshoot clamps to 1
        assert_eq!(
            check(&params(&md, Direction::Bearish, 0.01)).priced_in_fraction,
            1.0
        );
    }

    #[test]
    fn z_score_uses_default_vol_without_history() {
        let md = InMemoryMarketData::new();
        md.push_bar(bar(0, 100.0));
        md.set_price("X", 98.0, t0() + Duration::hours(2));
        let c = check(&params(&md, Direction::Bearish, 0.05));
        // elapsed 2h = 1/12 day; z = -0.02 / (0.02 * sqrt(1/12))
        let expected = -0.02 / (0.02 * (1.0f64 / 12.0).sqrt());
        assert!((c.abnormal_z.unwrap() - expected).abs() < 1e-6);
    }

    #[test]
    fn elapsed_is_floored_at_one_hour() {
        let md = InMemoryMarketData::new();
        md.push_bar(bar(0, 100.0));
        md.set_price("X", 101.0, t0());
        let mut p = params(&md, Direction::Bullish, 0.05);
        p.now = t0();
        let z = check(&p).abnormal_z.unwrap();
        assert!((z - 0.01 / (0.02 * (1.0f64 / 24.0).sqrt())).abs() < 1e-6);
    }

    #[test]
    fn missing_data_is_not_priced_in() {
        let md = InMemoryMarketData::new();
        let c = check(&params(&md, Direction::Bearish, 0.05));
        assert_eq!(c.priced_in_fraction, 0.0);
        assert!(
            c.reference_price.is_none()
                && c.price_now.is_none()
                && c.move_since_first_seen.is_none()
        );
        md.push_bar(bar(0, 100.0));
        let c = check(&params(&md, Direction::Bearish, 0.05));
        assert_eq!(c.reference_price, Some(100.0));
        assert!(c.price_now.is_none());
    }

    #[test]
    fn daily_vol_estimates_from_bars() {
        let md = InMemoryMarketData::new();
        // alternating +1% / -1% daily closes
        let mut px = 100.0;
        for d in (0..=12).rev() {
            md.push_bar(bar(d, px));
            px *= if d % 2 == 0 { 1.01 } else { 0.99 };
        }
        let vol = daily_vol(&md, "X", t0(), 30).unwrap();
        assert!((0.009..0.0115).contains(&vol), "{vol}");
        // constant prices => degenerate => None
        let flat = InMemoryMarketData::new();
        for d in 0..10 {
            flat.push_bar(bar(d, 50.0));
        }
        assert!(daily_vol(&flat, "X", t0(), 30).is_none());
        // too few bars
        let few = InMemoryMarketData::new();
        few.push_bar(bar(0, 1.0));
        few.push_bar(bar(1, 2.0));
        assert!(daily_vol(&few, "X", t0(), 30).is_none());
    }

    #[test]
    fn intraday_bars_collapse_to_daily() {
        let md = InMemoryMarketData::new();
        for d in (0..=8).rev() {
            for h in 0..3 {
                let mut b = bar(d, 100.0 + d as f64);
                b.start = t0() - Duration::days(d) + Duration::minutes(h);
                md.push_bar(b);
            }
        }
        // 8 daily returns despite 27 bars
        assert!(daily_vol(&md, "X", t0() + Duration::hours(1), 30).is_some());
    }
}
