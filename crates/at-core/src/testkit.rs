//! Shared fakes and fixtures. Every crate's tests use these so that layers agree
//! on the same sample world.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Mutex;

use chrono::{Duration, NaiveTime, TimeZone, Utc};

use crate::market::{InMemoryMarketData, MarketCalendar};
use crate::models::*;
use crate::universe::{Asset, AssetClass, AssetUniverse, HedgeProxy, Venue};

/// Fixed test instant: Wednesday 2026-03-11 09:00 UTC (12:00 Istanbul), all venues open.
pub fn t0() -> Timestamp {
    Utc.with_ymd_and_hms(2026, 3, 11, 9, 0, 0).unwrap()
}

/// Calendar where every venue is open unless explicitly closed.
#[derive(Debug, Default)]
pub struct FixedCalendar {
    closed: Mutex<BTreeSet<Venue>>,
    /// How long until a closed venue reopens.
    reopen_after: Duration,
}

impl FixedCalendar {
    pub fn all_open() -> Self {
        FixedCalendar {
            closed: Mutex::new(BTreeSet::new()),
            reopen_after: Duration::hours(12),
        }
    }

    pub fn with_closed(venues: &[Venue]) -> Self {
        let c = Self::all_open();
        for v in venues {
            c.set_closed(*v, true);
        }
        c
    }

    pub fn set_closed(&self, venue: Venue, closed: bool) {
        let mut g = self.closed.lock().unwrap();
        if closed {
            g.insert(venue);
        } else {
            g.remove(&venue);
        }
    }
}

impl MarketCalendar for FixedCalendar {
    fn is_open(&self, venue: Venue, _at: Timestamp) -> bool {
        !self.closed.lock().unwrap().contains(&venue)
    }

    fn next_open(&self, venue: Venue, at: Timestamp) -> Timestamp {
        if self.is_open(venue, at) {
            at
        } else {
            at + self.reopen_after
        }
    }

    /// TEFAS cut-off at 10:30 UTC (13:30 Istanbul) on the day of `at`.
    fn order_cutoff(&self, venue: Venue, at: Timestamp) -> Option<Timestamp> {
        match venue {
            Venue::Tefas => {
                let d = at.date_naive();
                Some(
                    Utc.from_utc_datetime(&d.and_time(NaiveTime::from_hms_opt(10, 30, 0).unwrap())),
                )
            }
            _ => None,
        }
    }
}

fn asset(
    symbol: &str,
    class: AssetClass,
    venue: Venue,
    ccy: &str,
    lot: f64,
    groups: &[&str],
) -> Asset {
    Asset {
        symbol: symbol.into(),
        name: symbol.into(),
        class,
        venue,
        currency: ccy.into(),
        lot_size: lot,
        min_qty: lot,
        groups: groups.iter().map(|s| s.to_string()).collect(),
        hedge_proxy: None,
        tradeable: true,
        safe_haven: false,
    }
}

/// Sample universe in TRY. Same symbols as config/universe.example.toml.
pub fn sample_universe() -> AssetUniverse {
    let mut gold = asset(
        "XAUTRY_G",
        AssetClass::Gold,
        Venue::GoldSpot,
        "TRY",
        0.01,
        &["gold"],
    );
    gold.safe_haven = true;
    let mut mm = asset(
        "FUND_MM",
        AssetClass::TefasFund,
        Venue::Tefas,
        "TRY",
        1.0,
        &["tefas", "money_market"],
    );
    mm.safe_haven = true;
    let mut thyao = asset(
        "THYAO",
        AssetClass::BistEquity,
        Venue::Bist,
        "TRY",
        1.0,
        &["bist", "airlines", "risk_on"],
    );
    thyao.hedge_proxy = Some(HedgeProxy {
        symbol: "US100".into(),
        beta: 0.5,
    });
    let mut akbnk = asset(
        "AKBNK",
        AssetClass::BistEquity,
        Venue::Bist,
        "TRY",
        1.0,
        &["bist", "banks", "rate_sensitive"],
    );
    akbnk.hedge_proxy = Some(HedgeProxy {
        symbol: "US100".into(),
        beta: 0.4,
    });
    let assets = vec![
        asset(
            "BTCTRY",
            AssetClass::Crypto,
            Venue::Crypto,
            "TRY",
            0.0001,
            &["crypto"],
        ),
        asset(
            "ETHTRY",
            AssetClass::Crypto,
            Venue::Crypto,
            "TRY",
            0.001,
            &["crypto"],
        ),
        gold,
        thyao,
        asset(
            "ASELS",
            AssetClass::BistEquity,
            Venue::Bist,
            "TRY",
            1.0,
            &["bist", "defense"],
        ),
        asset(
            "TUPRS",
            AssetClass::BistEquity,
            Venue::Bist,
            "TRY",
            1.0,
            &["bist", "energy"],
        ),
        akbnk,
        mm,
        asset(
            "FUND_LTB",
            AssetClass::TefasFund,
            Venue::Tefas,
            "TRY",
            1.0,
            &["tefas", "bonds", "rate_sensitive"],
        ),
        asset("USDTRY", AssetClass::Fx, Venue::Fx, "TRY", 1.0, &["fx"]),
        asset(
            "US100",
            AssetClass::UsFuture,
            Venue::CmeGlobex,
            "USD",
            0.1,
            &["us_futures"],
        ),
    ];
    AssetUniverse::new("TRY", assets).expect("valid sample universe")
}

/// Sample prices (illustrative, not market data).
pub fn sample_prices() -> BTreeMap<&'static str, f64> {
    BTreeMap::from([
        ("BTCTRY", 4_000_000.0),
        ("ETHTRY", 150_000.0),
        ("XAUTRY_G", 5_500.0),
        ("THYAO", 300.0),
        ("ASELS", 150.0),
        ("TUPRS", 200.0),
        ("AKBNK", 70.0),
        ("FUND_MM", 2.5),
        ("FUND_LTB", 1.8),
        ("USDTRY", 43.0),
        ("US100", 21_000.0),
    ])
}

/// Market data with every sample price set as a quote at `at`, plus one daily bar per symbol
/// for the 30 days before `at` at a constant price (so price_at works).
pub fn sample_market_data(at: Timestamp) -> InMemoryMarketData {
    let md = InMemoryMarketData::new();
    for (sym, px) in sample_prices() {
        md.set_price(sym, px, at);
        for d in (1..=30).rev() {
            md.push_bar(crate::market::Bar {
                symbol: sym.into(),
                start: at - Duration::days(d),
                open: px,
                high: px,
                low: px,
                close: px,
                volume: 1_000.0,
            });
        }
    }
    md
}

/// Portfolio valued at sample prices: equity 1,550,000 TRY.
pub fn sample_portfolio(at: Timestamp) -> PortfolioSnapshot {
    let px = sample_prices();
    let holdings = [
        ("BTCTRY", 0.05),
        ("XAUTRY_G", 20.0),
        ("THYAO", 500.0),
        ("FUND_LTB", 50_000.0),
    ];
    let positions: Vec<Position> = holdings
        .iter()
        .map(|(s, q)| Position {
            symbol: s.to_string(),
            quantity: *q,
            avg_price: px[s],
            market_price: px[s],
            market_value: q * px[s],
        })
        .collect();
    let cash = 1_000_000.0;
    let equity = cash + positions.iter().map(|p| p.market_value).sum::<f64>();
    PortfolioSnapshot {
        at,
        base_currency: "TRY".into(),
        cash,
        positions,
        equity,
        event_exposure: vec![],
        open_orders: 0,
    }
}

pub fn raw_item(
    source_id: &str,
    kind: SourceKind,
    title: &str,
    body: &str,
    at: Timestamp,
) -> RawItem {
    RawItem {
        id: new_id(),
        source_id: source_id.into(),
        source_kind: kind,
        received_at: at,
        published_at: Some(at),
        title: title.into(),
        body: body.into(),
        url: None,
        author: None,
        lang: None,
        metadata: BTreeMap::new(),
    }
}

pub fn sample_event(state: EventState, at: Timestamp) -> Event {
    Event {
        id: new_id(),
        first_seen: at,
        last_updated: at,
        state,
        title: "Sample event".into(),
        summary: "Sample event summary".into(),
        item_ids: vec![],
        source_ids: vec!["sample".into()],
        independent_sources: 1,
        credibility: 0.5,
    }
}

pub fn sample_signal(
    symbol: &str,
    direction: Direction,
    state: EventState,
    confidence: f64,
    at: Timestamp,
) -> Signal {
    Signal {
        id: new_id(),
        event_id: new_id(),
        created_at: at,
        symbol: symbol.into(),
        direction,
        confidence,
        expected_move: 0.05,
        event_state: state,
        event_credibility: 1.0,
        independent_sources: 1,
        catalyst: CatalystType::Geopolitical,
        horizon: TimeHorizon::Days,
        urgency: Urgency::Normal,
        reasoning: ReasoningTrace {
            model: "test".into(),
            raw_confidence: confidence,
            ..Default::default()
        },
    }
}
