//! TWAP slice planning.

use at_core::Asset;

/// Split `total` into at most `slices` lot-aligned child quantities that sum exactly to `total`.
///
/// The slice count is reduced when equal slices would fall below the asset's `min_qty`. Remainder
/// lots go to the earliest slices. Returns a single slice (the whole quantity) when it cannot be
/// split, and an empty vector for a non-positive or non-finite `total`.
pub fn plan_slices(total: f64, slices: u32, asset: &Asset) -> Vec<f64> {
    if !total.is_finite() || total <= 0.0 || !asset.lot_size.is_finite() || asset.lot_size <= 0.0 {
        return Vec::new();
    }
    let lots = (total / asset.lot_size).round();
    if lots < 1.0 || lots > u64::MAX as f64 / 2.0 {
        return vec![total];
    }
    let lots = lots as u64;
    let min_qty = asset.min_qty.max(0.0);
    let mut n = u64::from(slices.max(1)).min(lots);
    while n > 1 && ((lots / n) as f64) * asset.lot_size + 1e-12 < min_qty {
        n -= 1;
    }
    if n <= 1 {
        return vec![total];
    }
    let (base, rem) = (lots / n, lots % n);
    let mut out: Vec<f64> = (0..n)
        .map(|i| (base + u64::from(i < rem)) as f64 * asset.lot_size)
        .collect();
    // Absorb float dust so the slices sum to `total` as closely as representable.
    let sum: f64 = out.iter().sum();
    if let Some(last) = out.last_mut() {
        *last += total - sum;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use at_core::testkit::sample_universe;

    #[test]
    fn splits_evenly_with_remainder_front_loaded() {
        let u = sample_universe();
        let a = u.get("THYAO").unwrap(); // lot 1
        let s = plan_slices(1003.0, 5, a);
        assert_eq!(s, vec![201.0, 201.0, 201.0, 200.0, 200.0]);
        assert_eq!(s.iter().sum::<f64>(), 1003.0);
    }

    #[test]
    fn fractional_lots_sum_to_total() {
        let u = sample_universe();
        let a = u.get("BTCTRY").unwrap(); // lot 0.0001
        let s = plan_slices(0.0100, 4, a);
        assert_eq!(s.len(), 4);
        assert!((s.iter().sum::<f64>() - 0.01).abs() < 1e-12);
        assert!(s.iter().all(|q| *q >= a.min_qty));
    }

    #[test]
    fn small_quantity_reduces_slice_count() {
        let u = sample_universe();
        let a = u.get("THYAO").unwrap();
        assert_eq!(plan_slices(3.0, 5, a), vec![1.0, 1.0, 1.0]);
        assert_eq!(plan_slices(1.0, 5, a), vec![1.0]);
    }

    #[test]
    fn min_qty_limits_slices() {
        let u = sample_universe();
        let mut a = u.get("THYAO").unwrap().clone();
        a.min_qty = 10.0;
        assert_eq!(plan_slices(25.0, 5, &a), vec![13.0, 12.0]);
    }

    #[test]
    fn invalid_totals_yield_nothing() {
        let u = sample_universe();
        let a = u.get("THYAO").unwrap();
        assert!(plan_slices(f64::NAN, 3, a).is_empty());
        assert!(plan_slices(-1.0, 3, a).is_empty());
        assert!(plan_slices(0.0, 3, a).is_empty());
    }
}
