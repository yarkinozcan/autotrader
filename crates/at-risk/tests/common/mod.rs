//! Shared harness for the integration tests.
#![allow(dead_code)]

use std::sync::Arc;

use at_core::testkit::{sample_market_data, sample_portfolio, sample_universe, t0, FixedCalendar};
use at_core::*;
use at_risk::{RiskConfig, RiskEngine, RotationTarget};
use chrono::Duration;

pub struct Harness {
    pub engine: RiskEngine,
    pub clock: Arc<SimClock>,
    pub md: Arc<InMemoryMarketData>,
    pub cal: Arc<FixedCalendar>,
}

/// Config used by most tests: defaults plus the rotation map from the plan.
pub fn test_config() -> RiskConfig {
    let mut c = RiskConfig::default();
    c.rotation.insert(
        "geopolitical".into(),
        vec![RotationTarget {
            symbol: "XAUTRY_G".into(),
            fraction: 0.5,
        }],
    );
    c.rotation.insert(
        "technology".into(),
        vec![RotationTarget {
            symbol: "XAUTRY_G".into(),
            fraction: 0.5,
        }],
    );
    c.rotation.insert(
        "monetary_policy".into(),
        vec![RotationTarget {
            symbol: "FUND_MM".into(),
            fraction: 1.0,
        }],
    );
    c.max_quote_age_secs_by_venue
        .insert("tefas".into(), 36 * 3600);
    c
}

pub fn harness(cfg: RiskConfig) -> Harness {
    let clock = Arc::new(SimClock::new(t0()));
    let md = Arc::new(sample_market_data(t0()));
    let cal = Arc::new(FixedCalendar::all_open());
    let engine = RiskEngine::new(
        cfg,
        Arc::new(sample_universe()),
        md.clone(),
        cal.clone(),
        clock.clone(),
    )
    .unwrap();
    Harness {
        engine,
        clock,
        md,
        cal,
    }
}

pub fn default_harness() -> Harness {
    harness(test_config())
}

pub fn pf() -> PortfolioSnapshot {
    sample_portfolio(t0())
}

/// Rebuild a snapshot after editing positions: market values at sample prices, equity consistent.
pub fn pf_with(positions: &[(&str, f64)], cash: f64) -> PortfolioSnapshot {
    let px = at_core::testkit::sample_prices();
    let ps: Vec<Position> = positions
        .iter()
        .map(|(s, q)| Position {
            symbol: s.to_string(),
            quantity: *q,
            avg_price: px[s],
            market_price: px[s],
            market_value: q * px[s],
        })
        .collect();
    let equity = cash + ps.iter().map(|p| p.market_value).sum::<f64>();
    PortfolioSnapshot {
        at: t0(),
        base_currency: "TRY".into(),
        cash,
        positions: ps,
        equity,
        event_exposure: vec![],
        open_orders: 0,
    }
}

pub fn sig(symbol: &str, dir: Direction, state: EventState, conf: f64) -> Signal {
    at_core::testkit::sample_signal(symbol, dir, state, conf, t0())
}

pub fn check<'a>(d: &'a RiskDecision, name: &str) -> &'a CheckResult {
    d.checks.iter().find(|c| c.name == name).unwrap_or_else(|| {
        panic!(
            "no check {name} in {:?}",
            d.checks.iter().map(|c| &c.name).collect::<Vec<_>>()
        )
    })
}

pub fn has_check(d: &RiskDecision, name: &str) -> bool {
    d.checks.iter().any(|c| c.name == name)
}

pub fn intent<'a>(d: &'a RiskDecision, kind: IntentKind, symbol: &str) -> &'a OrderIntent {
    d.intents
        .iter()
        .find(|i| i.kind == kind && i.symbol == symbol)
        .unwrap_or_else(|| panic!("no {kind:?} {symbol} in {:#?}", d.intents))
}

pub fn later(h: &Harness, d: Duration) {
    h.clock.advance(d);
}

/// Re-stamp every sample quote at the harness clock's current time.
pub fn refresh(h: &Harness) {
    for (sym, px) in at_core::testkit::sample_prices() {
        h.md.set_price(sym, px, h.clock.now());
    }
}
