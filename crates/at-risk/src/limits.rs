//! Portfolio limit arithmetic. A [`Book`] is the engine's working copy of exposures for one
//! evaluation; limit functions return how much more base-currency notional each limit allows.

use std::collections::BTreeMap;

use at_core::{Asset, AssetUniverse, Id, PortfolioSnapshot, Side};

use crate::config::RiskConfig;

/// Result of one limit: remaining room in base-currency notional (never negative).
#[derive(Debug, Clone)]
pub struct Room {
    /// Check name for the audit log, e.g. `limit.position_weight`.
    pub name: String,
    pub room: f64,
    /// Human-readable arithmetic.
    pub detail: String,
}

/// Working copy of signed exposures (base currency) for one evaluation.
#[derive(Debug, Clone)]
pub struct Book {
    pub equity: f64,
    values: BTreeMap<String, f64>,
    /// Gross value attributed to the signal's event.
    event_value: f64,
}

impl Book {
    /// Build from a snapshot. Fails (reason string) on non-finite inputs rather than guessing.
    pub fn new(pf: &PortfolioSnapshot, event_id: Id) -> Result<Book, String> {
        if !(pf.equity.is_finite() && pf.equity > 0.0) {
            return Err(format!("equity {} is not finite and positive", pf.equity));
        }
        let mut values: BTreeMap<String, f64> = BTreeMap::new();
        for p in &pf.positions {
            if !p.market_value.is_finite() || !p.quantity.is_finite() {
                return Err(format!(
                    "position {} has non-finite quantity or market value",
                    p.symbol
                ));
            }
            *values.entry(p.symbol.clone()).or_insert(0.0) += p.market_value;
        }
        let mut event_value = 0.0;
        for e in pf.exposure_for_event(event_id) {
            if !e.quantity.is_finite() {
                return Err(format!("event exposure for {} is not finite", e.symbol));
            }
            let Some(pos) = pf.position(&e.symbol) else {
                continue;
            };
            if pos.quantity == 0.0 || pos.quantity.signum() != e.quantity.signum() {
                continue;
            }
            let unit = (pos.market_value / pos.quantity).abs();
            if !unit.is_finite() {
                return Err(format!("cannot value event exposure in {}", e.symbol));
            }
            event_value += e.quantity.abs().min(pos.quantity.abs()) * unit;
        }
        Ok(Book {
            equity: pf.equity,
            values,
            event_value,
        })
    }

    /// Signed exposure of `symbol`.
    pub fn value(&self, symbol: &str) -> f64 {
        self.values.get(symbol).copied().unwrap_or(0.0)
    }

    /// Replace a symbol's exposure with a freshly priced one.
    pub fn set_value(&mut self, symbol: &str, v: f64) {
        self.values.insert(symbol.to_string(), v);
    }

    pub fn event_value(&self) -> f64 {
        self.event_value
    }

    /// Apply a trade of `notional` (> 0) in `side` on `symbol`, attributed to the event.
    pub fn apply(&mut self, symbol: &str, side: Side, notional: f64) {
        *self.values.entry(symbol.to_string()).or_insert(0.0) += side.sign() * notional;
        self.event_value += notional;
    }

    /// Gross exposure of an asset group.
    pub fn group_gross(&self, universe: &AssetUniverse, group: &str) -> f64 {
        universe
            .in_group(group)
            .map(|a| self.value(&a.symbol).abs())
            .sum()
    }
}

/// Room under `max_position_weight` for a trade of `side` in `asset`.
pub fn position_room(book: &Book, cfg: &RiskConfig, asset: &Asset, side: Side) -> Room {
    let cap = cfg.max_position_weight * book.equity;
    let m = book.value(&asset.symbol);
    // |m + side*v| <= cap  =>  v <= cap - side*m
    let room = (cap - side.sign() * m).max(0.0);
    Room {
        name: "limit.position_weight".into(),
        room,
        detail: format!(
            "{}: current {:.2}, cap {:.2} ({:.1}% of equity {:.2}), room {:.2}",
            asset.symbol,
            m,
            cap,
            cfg.max_position_weight * 100.0,
            book.equity,
            room
        ),
    }
}

/// Rooms under every configured `max_group_weight` the asset belongs to (sorted by group).
pub fn group_rooms(
    book: &Book,
    cfg: &RiskConfig,
    universe: &AssetUniverse,
    asset: &Asset,
) -> Vec<Room> {
    let mut groups: Vec<&String> = asset
        .groups
        .iter()
        .filter(|g| cfg.max_group_weight.contains_key(*g))
        .collect();
    groups.sort();
    groups.dedup();
    groups
        .into_iter()
        .map(|g| {
            let cap = cfg.max_group_weight[g] * book.equity;
            let gross = book.group_gross(universe, g);
            let room = (cap - gross).max(0.0);
            Room {
                name: format!("limit.group_weight.{g}"),
                room,
                detail: format!(
                    "group {g}: gross {gross:.2}, cap {cap:.2} ({:.1}%), room {room:.2}",
                    cfg.max_group_weight[g] * 100.0
                ),
            }
        })
        .collect()
}

/// Room under `max_event_fraction` (gross value attributed to the event incl. earlier legs).
pub fn event_room(book: &Book, cfg: &RiskConfig) -> Room {
    let cap = cfg.max_event_fraction * book.equity;
    let room = (cap - book.event_value()).max(0.0);
    Room {
        name: "limit.event_exposure".into(),
        room,
        detail: format!(
            "event exposure {:.2}, cap {:.2} ({:.1}%), room {:.2}",
            book.event_value(),
            cap,
            cfg.max_event_fraction * 100.0,
            room
        ),
    }
}

/// Room under `max_daily_turnover`; `used` is notional already traded today plus earlier legs.
pub fn turnover_room(book: &Book, cfg: &RiskConfig, used: f64) -> Room {
    let cap = cfg.max_daily_turnover * book.equity;
    let room = (cap - used).max(0.0);
    Room {
        name: "limit.daily_turnover".into(),
        room,
        detail: format!(
            "turnover today {used:.2}, cap {cap:.2} ({:.1}%), room {room:.2}",
            cfg.max_daily_turnover * 100.0
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use at_core::testkit::{sample_portfolio, sample_universe, t0};
    use at_core::{new_id, EventExposure};

    #[test]
    fn position_room_long_and_short() {
        let u = sample_universe();
        let pf = sample_portfolio(t0());
        let cfg = RiskConfig::default();
        let book = Book::new(&pf, new_id()).unwrap();
        let btc = u.get("BTCTRY").unwrap(); // 200k of 1.55m
        let r = position_room(&book, &cfg, btc, Side::Buy);
        assert!((r.room - (0.25 * 1_550_000.0 - 200_000.0)).abs() < 1e-6);
        // selling short from a long position has more room than the cap alone
        let r2 = position_room(&book, &cfg, btc, Side::Sell);
        assert!((r2.room - (0.25 * 1_550_000.0 + 200_000.0)).abs() < 1e-6);
    }

    #[test]
    fn over_cap_gives_zero_room() {
        let u = sample_universe();
        let mut pf = sample_portfolio(t0());
        pf.positions[2].market_value = 900_000.0; // THYAO way over
        pf.equity = 2_000_000.0;
        let book = Book::new(&pf, new_id()).unwrap();
        let thy = u.get("THYAO").unwrap();
        assert_eq!(
            position_room(&book, &RiskConfig::default(), thy, Side::Buy).room,
            0.0
        );
    }

    #[test]
    fn group_room_uses_gross_of_all_members() {
        let u = sample_universe();
        let pf = sample_portfolio(t0());
        let book = Book::new(&pf, new_id()).unwrap();
        let cfg = RiskConfig::default();
        let rooms = group_rooms(&book, &cfg, &u, u.get("ETHTRY").unwrap());
        assert_eq!(rooms.len(), 1);
        assert!((rooms[0].room - (0.30 * 1_550_000.0 - 200_000.0)).abs() < 1e-6);
        // bist group: THYAO 150k
        let rooms = group_rooms(&book, &cfg, &u, u.get("ASELS").unwrap());
        assert!((rooms[0].room - (0.60 * 1_550_000.0 - 150_000.0)).abs() < 1e-6);
    }

    #[test]
    fn event_value_caps_attribution_at_held_quantity() {
        let mut pf = sample_portfolio(t0());
        let ev = new_id();
        pf.event_exposure = vec![
            EventExposure {
                event_id: ev,
                symbol: "THYAO".into(),
                quantity: 100.0,
            },
            // attributed more than held
            EventExposure {
                event_id: ev,
                symbol: "BTCTRY".into(),
                quantity: 5.0,
            },
            // not held at all
            EventExposure {
                event_id: ev,
                symbol: "ASELS".into(),
                quantity: 10.0,
            },
            // other event
            EventExposure {
                event_id: new_id(),
                symbol: "XAUTRY_G".into(),
                quantity: 20.0,
            },
        ];
        let book = Book::new(&pf, ev).unwrap();
        assert!((book.event_value() - (100.0 * 300.0 + 0.05 * 4_000_000.0)).abs() < 1e-6);
    }

    #[test]
    fn rejects_non_finite_snapshot() {
        let mut pf = sample_portfolio(t0());
        pf.positions[0].market_value = f64::NAN;
        assert!(Book::new(&pf, new_id()).is_err());
        let mut pf = sample_portfolio(t0());
        pf.equity = 0.0;
        assert!(Book::new(&pf, new_id()).is_err());
    }

    #[test]
    fn apply_updates_exposures() {
        let pf = sample_portfolio(t0());
        let mut book = Book::new(&pf, new_id()).unwrap();
        book.apply("THYAO", Side::Buy, 1000.0);
        assert!((book.value("THYAO") - 151_000.0).abs() < 1e-9);
        assert_eq!(book.event_value(), 1000.0);
        book.apply("US100", Side::Sell, 500.0);
        assert_eq!(book.value("US100"), -500.0);
    }

    #[test]
    fn turnover_room_subtracts_used() {
        let pf = sample_portfolio(t0());
        let book = Book::new(&pf, new_id()).unwrap();
        let r = turnover_room(&book, &RiskConfig::default(), 700_000.0);
        assert!((r.room - 75_000.0).abs() < 1e-6);
        assert_eq!(turnover_room(&book, &RiskConfig::default(), 9e9).room, 0.0);
    }
}
