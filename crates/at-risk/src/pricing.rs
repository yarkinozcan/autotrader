//! Quote validation and conversion to base currency. Everything that is not a finite,
//! positive, fresh, uncrossed price is rejected here, so the rest of the engine can trust
//! the numbers it receives.

use at_core::{to_base, Asset, AssetUniverse, MarketCalendar, MarketData, Quote, Timestamp, Venue};

use crate::config::RiskConfig;
use crate::schedule::{venue_status, VenueStatus};

/// A validated price for one asset.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Priced {
    /// Reference price in the asset's own currency (quote mid), finite and > 0.
    pub reference: f64,
    /// Multiplier from the asset's currency to the base currency, finite and > 0.
    pub fx: f64,
    /// Time of the quote used.
    pub quote_at: Timestamp,
    /// Venue status at evaluation time.
    pub status: VenueStatus,
}

impl Priced {
    /// Reference price per unit in the base currency.
    pub fn unit_base(&self) -> f64 {
        self.reference * self.fx
    }
}

/// `x` is finite and strictly positive.
pub fn finite_pos(x: f64) -> bool {
    x.is_finite() && x > 0.0
}

/// Everything price lookup needs.
pub struct PriceSource<'a> {
    pub md: &'a dyn MarketData,
    pub calendar: &'a dyn MarketCalendar,
    pub universe: &'a AssetUniverse,
    pub cfg: &'a RiskConfig,
    pub now: Timestamp,
}

impl PriceSource<'_> {
    fn validate_quote(&self, q: &Quote, venue: Venue, status: VenueStatus) -> Result<f64, String> {
        let mid = q.mid();
        if !finite_pos(mid) || !finite_pos(q.last) {
            return Err(format!(
                "{}: non-finite or non-positive price (mid {mid}, last {})",
                q.symbol, q.last
            ));
        }
        if let (Some(b), Some(a)) = (q.bid, q.ask) {
            if !b.is_finite() || !a.is_finite() || b <= 0.0 || a <= 0.0 {
                return Err(format!("{}: invalid bid/ask ({b}/{a})", q.symbol));
            }
            if a < b {
                return Err(format!("{}: crossed book (bid {b} > ask {a})", q.symbol));
            }
            let spread = (a - b) / mid;
            if spread > self.cfg.max_spread_fraction {
                return Err(format!(
                    "{}: spread {:.4} exceeds max_spread_fraction {:.4}",
                    q.symbol, spread, self.cfg.max_spread_fraction
                ));
            }
        }
        let age = (self.now - q.at).num_seconds();
        if age < -(self.cfg.max_clock_skew_secs as i64) {
            return Err(format!(
                "{}: quote timestamp is {}s in the future",
                q.symbol, -age
            ));
        }
        let limit = if status.open {
            self.cfg.quote_age_limit(venue)
        } else {
            self.cfg.max_closed_quote_age_secs
        } as i64;
        if age > limit {
            return Err(format!(
                "{}: quote is {age}s old, limit {limit}s ({})",
                q.symbol,
                if status.open {
                    "venue open"
                } else {
                    "venue closed"
                }
            ));
        }
        Ok(mid)
    }

    /// Multiplier from `currency` to the universe base currency, validating the FX quote too.
    fn fx_multiplier(&self, currency: &str) -> Result<f64, String> {
        let base = self.universe.base_currency();
        if currency.eq_ignore_ascii_case(base) {
            return Ok(1.0);
        }
        let pair = format!("{}{}", currency.to_uppercase(), base.to_uppercase());
        let q = self
            .md
            .quote(&pair)
            .ok_or_else(|| format!("no FX quote {pair}"))?;
        let venue = self
            .universe
            .get(&pair)
            .map(|a| a.venue)
            .unwrap_or(Venue::Fx);
        let status = venue_status(self.calendar, venue, self.now);
        self.validate_quote(&q, venue, status)?;
        let m = to_base(self.md, 1.0, currency, base)
            .ok_or_else(|| format!("cannot convert {currency} to {base}"))?;
        if finite_pos(m) {
            Ok(m)
        } else {
            Err(format!("FX {pair} multiplier invalid: {m}"))
        }
    }

    /// Validated price of an asset, or the reason it cannot be priced.
    pub fn price(&self, asset: &Asset) -> Result<Priced, String> {
        let status = venue_status(self.calendar, asset.venue, self.now);
        let q = self
            .md
            .quote(&asset.symbol)
            .ok_or_else(|| format!("{}: no quote", asset.symbol))?;
        let reference = self.validate_quote(&q, asset.venue, status)?;
        let fx = self.fx_multiplier(&asset.currency)?;
        if !finite_pos(reference * fx) {
            return Err(format!("{}: base price not finite", asset.symbol));
        }
        Ok(Priced {
            reference,
            fx,
            quote_at: q.at,
            status,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use at_core::testkit::{sample_market_data, sample_universe, t0, FixedCalendar};
    use chrono::Duration;

    fn src<'a>(
        md: &'a dyn MarketData,
        cal: &'a dyn MarketCalendar,
        u: &'a AssetUniverse,
        cfg: &'a RiskConfig,
        now: Timestamp,
    ) -> PriceSource<'a> {
        PriceSource {
            md,
            calendar: cal,
            universe: u,
            cfg,
            now,
        }
    }

    #[test]
    fn prices_base_and_foreign_assets() {
        let (md, cal, u, cfg) = (
            sample_market_data(t0()),
            FixedCalendar::all_open(),
            sample_universe(),
            RiskConfig::default(),
        );
        let s = src(&md, &cal, &u, &cfg, t0());
        let thy = s.price(u.get("THYAO").unwrap()).unwrap();
        assert_eq!(thy.unit_base(), 300.0);
        let us = s.price(u.get("US100").unwrap()).unwrap();
        assert_eq!(us.unit_base(), 21_000.0 * 43.0);
    }

    #[test]
    fn rejects_stale_open_but_accepts_stale_closed_within_valve() {
        let (md, u, cfg) = (
            sample_market_data(t0()),
            sample_universe(),
            RiskConfig::default(),
        );
        let later = t0() + Duration::hours(2);
        let open = FixedCalendar::all_open();
        assert!(src(&md, &open, &u, &cfg, later)
            .price(u.get("THYAO").unwrap())
            .is_err());
        let closed = FixedCalendar::with_closed(&[Venue::Bist]);
        assert!(src(&md, &closed, &u, &cfg, later)
            .price(u.get("THYAO").unwrap())
            .is_ok());
        let way_later = t0() + Duration::days(9);
        assert!(src(&md, &closed, &u, &cfg, way_later)
            .price(u.get("THYAO").unwrap())
            .is_err());
    }

    #[test]
    fn rejects_bad_numbers() {
        let u = sample_universe();
        let cfg = RiskConfig::default();
        let cal = FixedCalendar::all_open();
        for px in [0.0, -1.0, f64::NAN, f64::INFINITY] {
            let md = sample_market_data(t0());
            md.update_quote(Quote {
                symbol: "THYAO".into(),
                bid: None,
                ask: None,
                last: px,
                at: t0(),
            });
            assert!(
                src(&md, &cal, &u, &cfg, t0())
                    .price(u.get("THYAO").unwrap())
                    .is_err(),
                "px {px}"
            );
        }
        let md = sample_market_data(t0());
        md.update_quote(Quote {
            symbol: "THYAO".into(),
            bid: Some(310.0),
            ask: Some(300.0),
            last: 305.0,
            at: t0(),
        });
        assert!(src(&md, &cal, &u, &cfg, t0())
            .price(u.get("THYAO").unwrap())
            .unwrap_err()
            .contains("crossed"));
        md.update_quote(Quote {
            symbol: "THYAO".into(),
            bid: Some(200.0),
            ask: Some(300.0),
            last: 250.0,
            at: t0(),
        });
        assert!(src(&md, &cal, &u, &cfg, t0())
            .price(u.get("THYAO").unwrap())
            .unwrap_err()
            .contains("spread"));
        md.update_quote(Quote {
            symbol: "THYAO".into(),
            bid: None,
            ask: None,
            last: 300.0,
            at: t0() + Duration::hours(1),
        });
        assert!(src(&md, &cal, &u, &cfg, t0())
            .price(u.get("THYAO").unwrap())
            .unwrap_err()
            .contains("future"));
    }

    #[test]
    fn missing_fx_rejects_foreign_asset() {
        let u = sample_universe();
        let md = InMemoryOnly::without_fx();
        let cal = FixedCalendar::all_open();
        let cfg = RiskConfig::default();
        assert!(src(&md.0, &cal, &u, &cfg, t0())
            .price(u.get("US100").unwrap())
            .is_err());
    }

    struct InMemoryOnly(at_core::InMemoryMarketData);
    impl InMemoryOnly {
        fn without_fx() -> Self {
            let m = at_core::InMemoryMarketData::new();
            m.set_price("US100", 21_000.0, t0());
            InMemoryOnly(m)
        }
    }
}
