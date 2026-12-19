//! Pure sizing arithmetic. No state, no I/O.

use at_core::{Asset, Side};

/// Strip binary float noise (`3 * 0.1 = 0.30000000000000004`) so quantities print and compare cleanly.
fn clean(x: f64) -> f64 {
    let c = (x * 1e10).round() / 1e10;
    if c.is_finite() && (c - x).abs() < 1e-9 {
        c
    } else {
        x
    }
}

/// Round `qty` down to a lot multiple that never exceeds `cap` (and is 0 below `min_qty`).
///
/// `Asset::round_qty` tolerates 1e-9 of float noise upwards, which could push a sale one
/// epsilon above the held quantity; this wrapper steps down a lot in that case.
pub fn round_within(asset: &Asset, qty: f64, cap: f64) -> f64 {
    if !qty.is_finite() || !cap.is_finite() || qty <= 0.0 || cap <= 0.0 {
        return 0.0;
    }
    let mut r = clean(asset.round_qty(qty.min(cap)));
    if r > cap {
        r = clean(asset.round_qty(r - asset.lot_size));
    }
    if r > cap || !r.is_finite() {
        0.0
    } else {
        r
    }
}

/// Units to sell for a bearish signal: `held * max_reduce_fraction * confidence`, never above `held`.
pub fn reduce_quantity(held: f64, max_reduce_fraction: f64, confidence: f64) -> f64 {
    if !(held.is_finite() && held > 0.0) {
        return 0.0;
    }
    (held * max_reduce_fraction * confidence).clamp(0.0, held)
}

/// Base-currency value a bullish signal asks to add: `max_increase_weight * confidence * equity`.
pub fn increase_value(equity: f64, max_increase_weight: f64, confidence: f64) -> f64 {
    if !(equity.is_finite() && equity > 0.0) {
        return 0.0;
    }
    (max_increase_weight * confidence * equity).max(0.0)
}

/// Worst acceptable price: below the reference for sells, above it for buys.
pub fn protection_price(reference: f64, side: Side, band: f64) -> f64 {
    match side {
        Side::Buy => reference * (1.0 + band),
        Side::Sell => reference * (1.0 - band),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use at_core::testkit::sample_universe;

    #[test]
    fn rounds_down_to_lot_and_never_above_cap() {
        let u = sample_universe();
        let btc = u.get("BTCTRY").unwrap(); // lot 0.0001
        assert!((round_within(btc, 0.01239, 1.0) - 0.0123).abs() < 1e-12);
        let thy = u.get("THYAO").unwrap(); // lot 1
                                           // cap 2.9999999999 would round (via +1e-9 tolerance) to 3 > cap
        assert_eq!(round_within(thy, 3.0, 2.999_999_999_9), 2.0);
        assert_eq!(round_within(thy, 0.4, 100.0), 0.0);
        assert_eq!(round_within(thy, f64::NAN, 100.0), 0.0);
        assert_eq!(round_within(thy, 5.0, f64::INFINITY), 0.0);
        assert_eq!(round_within(thy, -1.0, 5.0), 0.0);
    }

    #[test]
    fn reduce_is_fraction_times_confidence() {
        assert!((reduce_quantity(500.0, 0.6, 0.5) - 150.0).abs() < 1e-12);
        assert_eq!(reduce_quantity(0.0, 1.0, 1.0), 0.0);
        assert_eq!(reduce_quantity(-3.0, 1.0, 1.0), 0.0);
        assert_eq!(reduce_quantity(10.0, 1.0, 7.0), 10.0);
    }

    #[test]
    fn increase_value_scales() {
        assert!((increase_value(1_000_000.0, 0.08, 0.5) - 40_000.0).abs() < 1e-9);
        assert_eq!(increase_value(0.0, 0.08, 0.5), 0.0);
        assert_eq!(increase_value(f64::NAN, 0.08, 0.5), 0.0);
    }

    #[test]
    fn protection_bands() {
        assert!((protection_price(100.0, Side::Buy, 0.01) - 101.0).abs() < 1e-12);
        assert!((protection_price(100.0, Side::Sell, 0.03) - 97.0).abs() < 1e-12);
    }
}
