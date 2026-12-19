//! Portfolio ledger: positions with weighted average price, cash, realized PnL and per-event exposure.
//!
//! Realized PnL is in the base currency and converts both legs at the fill-time FX rate, so it
//! ignores FX movement between entry and exit. Fees are tracked separately and never folded into
//! `realized_pnl`.

use std::collections::BTreeMap;

use at_core::{
    to_base, AssetUniverse, EventExposure, Fill, Id, MarketData, PortfolioSnapshot, Position,
    Timestamp,
};

use crate::valid_price;

/// Quantities below this are treated as flat.
const DUST: f64 = 1e-12;

/// Why a fill could not be booked.
#[derive(Debug, thiserror::Error, PartialEq)]
pub enum LedgerError {
    /// The fill had a non-finite or non-positive price/quantity/fx or a negative fee.
    #[error("invalid fill: {0}")]
    InvalidFill(String),
}

/// A held position.
#[derive(Debug, Clone, PartialEq)]
pub struct LedgerPosition {
    /// Signed units (negative = short).
    pub quantity: f64,
    /// Weighted average entry price in the asset's own currency.
    pub avg_price: f64,
}

#[derive(Debug, Clone, Copy)]
struct Mark {
    price: f64,
    fx: f64,
}

/// The engine's book of record.
#[derive(Debug, Clone)]
pub struct Ledger {
    base_currency: String,
    cash: f64,
    positions: BTreeMap<String, LedgerPosition>,
    marks: BTreeMap<String, Mark>,
    realized_pnl: f64,
    fees_paid: f64,
    event_exposure: BTreeMap<(Id, String), f64>,
}

impl Ledger {
    /// New ledger with `starting_cash` in `base_currency`.
    pub fn new(base_currency: impl Into<String>, starting_cash: f64) -> Self {
        Ledger {
            base_currency: base_currency.into(),
            cash: starting_cash,
            positions: BTreeMap::new(),
            marks: BTreeMap::new(),
            realized_pnl: 0.0,
            fees_paid: 0.0,
            event_exposure: BTreeMap::new(),
        }
    }

    /// Replace the book with a saved portfolio (cash, positions, marks and event exposure), so a
    /// restarted engine carries on from where it stopped. Realized PnL and fee totals restart at 0.
    pub fn restore(&mut self, snap: &PortfolioSnapshot) {
        self.cash = snap.cash;
        self.positions.clear();
        self.marks.clear();
        self.event_exposure.clear();
        for p in &snap.positions {
            if !(p.quantity.is_finite() && p.quantity != 0.0) {
                continue;
            }
            self.positions.insert(
                p.symbol.clone(),
                LedgerPosition {
                    quantity: p.quantity,
                    avg_price: p.avg_price,
                },
            );
            let denom = p.quantity * p.market_price;
            let fx = if denom.abs() > 0.0 && (p.market_value / denom).is_finite() {
                p.market_value / denom
            } else {
                1.0
            };
            self.marks.insert(
                p.symbol.clone(),
                Mark {
                    price: p.market_price,
                    fx,
                },
            );
        }
        for e in &snap.event_exposure {
            self.event_exposure
                .insert((e.event_id, e.symbol.clone()), e.quantity);
        }
    }

    /// Cash in the base currency.
    pub fn cash(&self) -> f64 {
        self.cash
    }

    /// Cumulative realized PnL (base currency, before fees).
    pub fn realized_pnl(&self) -> f64 {
        self.realized_pnl
    }

    /// Cumulative fees (base currency).
    pub fn fees_paid(&self) -> f64 {
        self.fees_paid
    }

    /// Position in `symbol`, if any.
    pub fn position(&self, symbol: &str) -> Option<&LedgerPosition> {
        self.positions.get(symbol)
    }

    /// All positions sorted by symbol.
    pub fn positions(&self) -> impl Iterator<Item = (&String, &LedgerPosition)> {
        self.positions.iter()
    }

    /// Signed exposure attributed to `(event_id, symbol)`.
    pub fn event_exposure(&self, event_id: Id, symbol: &str) -> f64 {
        self.event_exposure
            .get(&(event_id, symbol.to_string()))
            .copied()
            .unwrap_or(0.0)
    }

    /// Book a fill. `fx_rate` converts the asset's currency to the base currency (1.0 if equal).
    /// Returns the realized PnL produced by this fill.
    pub fn apply_fill(&mut self, fill: &Fill, fx_rate: f64) -> Result<f64, LedgerError> {
        if !valid_price(fill.price) {
            return Err(LedgerError::InvalidFill(format!(
                "price {} for {}",
                fill.price, fill.symbol
            )));
        }
        if !fill.quantity.is_finite() || fill.quantity <= 0.0 {
            return Err(LedgerError::InvalidFill(format!(
                "quantity {} for {}",
                fill.quantity, fill.symbol
            )));
        }
        if !fill.fee.is_finite() || fill.fee < 0.0 {
            return Err(LedgerError::InvalidFill(format!(
                "fee {} for {}",
                fill.fee, fill.symbol
            )));
        }
        if !valid_price(fx_rate) {
            return Err(LedgerError::InvalidFill(format!(
                "fx rate {fx_rate} for {}",
                fill.symbol
            )));
        }

        let delta = fill.side.sign() * fill.quantity;
        let (old_qty, old_avg) = self
            .positions
            .get(&fill.symbol)
            .map_or((0.0, 0.0), |p| (p.quantity, p.avg_price));
        let new_qty = old_qty + delta;
        let mut realized = 0.0;
        let new_avg;
        if old_qty.abs() < DUST || old_qty.signum() == delta.signum() {
            // Opening or adding: weighted average.
            new_avg = (old_qty.abs() * old_avg + fill.quantity * fill.price)
                / (old_qty.abs() + fill.quantity);
        } else {
            let closed = old_qty.abs().min(fill.quantity);
            realized = closed * (fill.price - old_avg) * old_qty.signum() * fx_rate;
            // Reducing keeps the average; flipping through zero re-opens at the fill price.
            new_avg = if fill.quantity > old_qty.abs() + DUST {
                fill.price
            } else {
                old_avg
            };
        }

        if new_qty.abs() < DUST {
            self.positions.remove(&fill.symbol);
        } else {
            self.positions.insert(
                fill.symbol.clone(),
                LedgerPosition {
                    quantity: new_qty,
                    avg_price: new_avg,
                },
            );
        }
        self.cash -= delta * fill.price * fx_rate + fill.fee;
        self.fees_paid += fill.fee;
        self.realized_pnl += realized;
        self.marks.insert(
            fill.symbol.clone(),
            Mark {
                price: fill.price,
                fx: fx_rate,
            },
        );

        if let Some(event_id) = fill.event_id {
            let key = (event_id, fill.symbol.clone());
            let v = self.event_exposure.get(&key).copied().unwrap_or(0.0) + delta;
            if v.abs() < DUST {
                self.event_exposure.remove(&key);
            } else {
                self.event_exposure.insert(key, v);
            }
        }
        Ok(realized)
    }

    /// Mark to market. A missing or invalid quote/FX falls back to the last known mark.
    pub fn snapshot(
        &mut self,
        at: Timestamp,
        md: &dyn MarketData,
        universe: &AssetUniverse,
        open_orders: u32,
    ) -> PortfolioSnapshot {
        let mut positions = Vec::with_capacity(self.positions.len());
        for (symbol, p) in &self.positions {
            let ccy = universe
                .get(symbol)
                .map_or(self.base_currency.as_str(), |a| a.currency.as_str());
            let prev = self.marks.get(symbol).copied();
            let quote_px = md
                .quote(symbol)
                .map(|q| q.mid())
                .filter(|px| valid_price(*px));
            let fx = to_base(md, 1.0, ccy, &self.base_currency)
                .filter(|v| valid_price(*v))
                .or(prev.map(|m| m.fx))
                .unwrap_or(1.0);
            let price = quote_px.or(prev.map(|m| m.price)).unwrap_or(p.avg_price);
            self.marks.insert(symbol.clone(), Mark { price, fx });
            positions.push(Position {
                symbol: symbol.clone(),
                quantity: p.quantity,
                avg_price: p.avg_price,
                market_price: price,
                market_value: p.quantity * price * fx,
            });
        }
        let equity = self.cash + positions.iter().map(|p| p.market_value).sum::<f64>();
        let event_exposure = self
            .event_exposure
            .iter()
            .map(|((event_id, symbol), q)| EventExposure {
                event_id: *event_id,
                symbol: symbol.clone(),
                quantity: *q,
            })
            .collect();
        PortfolioSnapshot {
            at,
            base_currency: self.base_currency.clone(),
            cash: self.cash,
            positions,
            equity,
            event_exposure,
            open_orders,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use at_core::testkit::{sample_market_data, sample_universe, t0};
    use at_core::{new_id, Side};

    fn fill(symbol: &str, side: Side, qty: f64, price: f64, fee: f64, event: Option<Id>) -> Fill {
        Fill {
            id: new_id(),
            order_id: new_id(),
            intent_id: new_id(),
            event_id: event,
            symbol: symbol.into(),
            side,
            quantity: qty,
            price,
            fee,
            at: t0(),
            broker: "paper".into(),
        }
    }

    #[test]
    fn weighted_average_and_cash() {
        let mut l = Ledger::new("TRY", 100_000.0);
        l.apply_fill(&fill("THYAO", Side::Buy, 100.0, 300.0, 10.0, None), 1.0)
            .unwrap();
        l.apply_fill(&fill("THYAO", Side::Buy, 300.0, 310.0, 20.0, None), 1.0)
            .unwrap();
        let p = l.position("THYAO").unwrap();
        assert_eq!(p.quantity, 400.0);
        assert!((p.avg_price - 307.5).abs() < 1e-9);
        assert!((l.cash() - (100_000.0 - 30_000.0 - 93_000.0 - 30.0)).abs() < 1e-6);
        assert!((l.fees_paid() - 30.0).abs() < 1e-12);
    }

    #[test]
    fn realized_pnl_on_partial_and_full_close() {
        let mut l = Ledger::new("TRY", 1_000_000.0);
        l.apply_fill(&fill("THYAO", Side::Buy, 100.0, 300.0, 0.0, None), 1.0)
            .unwrap();
        let r = l
            .apply_fill(&fill("THYAO", Side::Sell, 40.0, 330.0, 5.0, None), 1.0)
            .unwrap();
        assert!((r - 1_200.0).abs() < 1e-9);
        let p = l.position("THYAO").unwrap();
        assert_eq!(p.quantity, 60.0);
        assert_eq!(p.avg_price, 300.0);
        let r = l
            .apply_fill(&fill("THYAO", Side::Sell, 60.0, 290.0, 0.0, None), 1.0)
            .unwrap();
        assert!((r + 600.0).abs() < 1e-9);
        assert!(l.position("THYAO").is_none());
        assert!((l.realized_pnl() - 600.0).abs() < 1e-9);
        // cash: -30000 + 13200 - 5 + 17400
        assert!((l.cash() - (1_000_000.0 - 30_000.0 + 13_200.0 - 5.0 + 17_400.0)).abs() < 1e-6);
    }

    #[test]
    fn foreign_currency_uses_fx_rate() {
        let mut l = Ledger::new("TRY", 10_000_000.0);
        l.apply_fill(&fill("US100", Side::Buy, 1.0, 21_000.0, 0.0, None), 43.0)
            .unwrap();
        assert!((l.cash() - (10_000_000.0 - 903_000.0)).abs() < 1e-6);
        let r = l
            .apply_fill(&fill("US100", Side::Sell, 1.0, 21_100.0, 0.0, None), 44.0)
            .unwrap();
        assert!((r - 100.0 * 44.0).abs() < 1e-9);
    }

    #[test]
    fn flipping_through_zero_reopens_at_fill_price() {
        let mut l = Ledger::new("TRY", 1_000_000.0);
        l.apply_fill(&fill("THYAO", Side::Buy, 10.0, 100.0, 0.0, None), 1.0)
            .unwrap();
        let r = l
            .apply_fill(&fill("THYAO", Side::Sell, 25.0, 110.0, 0.0, None), 1.0)
            .unwrap();
        assert!((r - 100.0).abs() < 1e-9);
        let p = l.position("THYAO").unwrap();
        assert_eq!(p.quantity, -15.0);
        assert_eq!(p.avg_price, 110.0);
    }

    #[test]
    fn invalid_fills_are_not_booked() {
        let mut l = Ledger::new("TRY", 1000.0);
        for (qty, px, fee, fx) in [
            (1.0, f64::NAN, 0.0, 1.0),
            (1.0, f64::INFINITY, 0.0, 1.0),
            (1.0, 0.0, 0.0, 1.0),
            (1.0, -5.0, 0.0, 1.0),
            (0.0, 5.0, 0.0, 1.0),
            (f64::NAN, 5.0, 0.0, 1.0),
            (1.0, 5.0, -1.0, 1.0),
            (1.0, 5.0, f64::NAN, 1.0),
            (1.0, 5.0, 0.0, 0.0),
        ] {
            assert!(l
                .apply_fill(&fill("THYAO", Side::Buy, qty, px, fee, None), fx)
                .is_err());
        }
        assert_eq!(l.cash(), 1000.0);
        assert!(l.position("THYAO").is_none());
    }

    #[test]
    fn event_exposure_tracks_signed_quantity() {
        let mut l = Ledger::new("TRY", 1_000_000.0);
        let ev = new_id();
        l.apply_fill(&fill("THYAO", Side::Buy, 50.0, 300.0, 0.0, Some(ev)), 1.0)
            .unwrap();
        l.apply_fill(&fill("THYAO", Side::Buy, 10.0, 300.0, 0.0, None), 1.0)
            .unwrap();
        assert_eq!(l.event_exposure(ev, "THYAO"), 50.0);
        l.apply_fill(&fill("THYAO", Side::Sell, 20.0, 300.0, 0.0, Some(ev)), 1.0)
            .unwrap();
        assert_eq!(l.event_exposure(ev, "THYAO"), 30.0);
        l.apply_fill(&fill("THYAO", Side::Sell, 30.0, 300.0, 0.0, Some(ev)), 1.0)
            .unwrap();
        assert_eq!(l.event_exposure(ev, "THYAO"), 0.0);
        let snap = l.snapshot(t0(), &sample_market_data(t0()), &sample_universe(), 0);
        assert!(snap.event_exposure.is_empty());
        // Selling-driven event exposure is negative.
        l.apply_fill(&fill("THYAO", Side::Sell, 5.0, 300.0, 0.0, Some(ev)), 1.0)
            .unwrap();
        assert_eq!(l.event_exposure(ev, "THYAO"), -5.0);
    }

    #[test]
    fn snapshot_marks_to_market_with_fx_and_fallback() {
        let mut l = Ledger::new("TRY", 1_000_000.0);
        l.apply_fill(&fill("THYAO", Side::Buy, 100.0, 290.0, 0.0, None), 1.0)
            .unwrap();
        l.apply_fill(&fill("US100", Side::Buy, 2.0, 20_000.0, 0.0, None), 43.0)
            .unwrap();
        let md = sample_market_data(t0());
        let u = sample_universe();
        let s = l.snapshot(t0(), &md, &u, 3);
        assert_eq!(s.open_orders, 3);
        assert_eq!(s.base_currency, "TRY");
        let thy = s.position("THYAO").unwrap();
        assert_eq!(thy.market_price, 300.0);
        assert_eq!(thy.market_value, 30_000.0);
        assert_eq!(thy.avg_price, 290.0);
        let us = s.position("US100").unwrap();
        assert!((us.market_value - 2.0 * 21_000.0 * 43.0).abs() < 1e-6);
        let sum: f64 = s.positions.iter().map(|p| p.market_value).sum();
        assert!((s.equity - (s.cash + sum)).abs() < 1e-6);
        // Empty market data: falls back to last marks, never zero.
        let empty = at_core::InMemoryMarketData::new();
        let s2 = l.snapshot(t0(), &empty, &u, 0);
        assert_eq!(s2.position("THYAO").unwrap().market_price, 300.0);
        assert!((s2.position("US100").unwrap().market_value - 2.0 * 21_000.0 * 43.0).abs() < 1e-6);
    }
}
