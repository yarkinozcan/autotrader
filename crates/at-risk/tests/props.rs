//! Property tests: invariants that must hold for arbitrary signals, portfolios, modes and calendars.

#![allow(clippy::field_reassign_with_default)]

mod common;

use std::collections::BTreeMap;
use std::sync::Arc;

use at_core::testkit::{sample_market_data, sample_prices, sample_universe, t0, FixedCalendar};
use at_core::*;
use at_risk::{RiskConfig, RiskEngine};
use chrono::Duration;
use common::*;
use proptest::prelude::*;

const HOLDABLE: [(&str, f64); 10] = [
    ("BTCTRY", 0.5),
    ("ETHTRY", 20.0),
    ("XAUTRY_G", 500.0),
    ("THYAO", 20_000.0),
    ("ASELS", 20_000.0),
    ("TUPRS", 20_000.0),
    ("AKBNK", 50_000.0),
    ("FUND_MM", 1_000_000.0),
    ("FUND_LTB", 2_000_000.0),
    ("US100", 2.0),
];
const SYMBOLS: [&str; 11] = [
    "BTCTRY", "ETHTRY", "XAUTRY_G", "THYAO", "ASELS", "TUPRS", "AKBNK", "FUND_MM", "FUND_LTB",
    "USDTRY", "US100",
];
const CATALYSTS: [CatalystType; 8] = [
    CatalystType::Technology,
    CatalystType::MonetaryPolicy,
    CatalystType::Geopolitical,
    CatalystType::Political,
    CatalystType::Regulatory,
    CatalystType::Corporate,
    CatalystType::Macro,
    CatalystType::Other,
];

#[derive(Debug, Clone)]
struct Scenario {
    mode: u8,
    allow_short: bool,
    closed: [bool; 3], // Bist, Tefas, CmeGlobex
    cash: f64,
    holdings: Vec<f64>, // fraction of HOLDABLE max, in [0, 1] (US100: negative short when > 0.5)
    exposure: Vec<f64>, // fraction of held attributed to the signal's event
    poison: u8,         // 0 none, otherwise inject a non-finite value
    cfg_variant: u8,
    signals: Vec<SigSpec>,
}

#[derive(Debug, Clone)]
struct SigSpec {
    symbol: usize,
    bullish: bool,
    state: u8,
    confidence: f64,
    nan_conf: bool,
    urgent: bool,
    catalyst: usize,
    age_secs: i64,
    event: u8, // few distinct events so idempotency and cooldown are exercised
}

fn sig_spec() -> impl Strategy<Value = SigSpec> {
    (
        0..SYMBOLS.len(),
        any::<bool>(),
        prop_oneof![1 => Just(0u8), 3 => Just(1u8), 3 => Just(2u8), 1 => Just(3u8)],
        0.35..=1.0f64,
        0u8..40,
        any::<bool>(),
        0..CATALYSTS.len(),
        -10i64..1900,
        0u8..3,
    )
        .prop_map(
            |(symbol, bullish, state, confidence, nan, urgent, catalyst, age_secs, event)| {
                SigSpec {
                    symbol,
                    bullish,
                    state,
                    confidence,
                    nan_conf: nan == 0,
                    urgent,
                    catalyst,
                    age_secs,
                    event,
                }
            },
        )
}

fn scenario() -> impl Strategy<Value = Scenario> {
    (
        (
            prop_oneof![1 => Just(1u8), 1 => Just(2u8), 6 => Just(0u8)],
            any::<bool>(),
            any::<[bool; 3]>(),
            0.0..3_000_000.0f64,
        ),
        prop::collection::vec(
            prop_oneof![2 => Just(0.0), 8 => 0.1..=1.0f64],
            HOLDABLE.len(),
        ),
        prop::collection::vec(0.0..1.5f64, HOLDABLE.len()),
        (prop_oneof![20 => Just(0u8), 1 => 1u8..5], 0u8..3),
        prop::collection::vec(sig_spec(), 1..5),
    )
        .prop_map(
            |(
                (mode, allow_short, closed, cash),
                holdings,
                exposure,
                (poison, cfg_variant),
                signals,
            )| Scenario {
                mode,
                allow_short,
                closed,
                cash,
                holdings,
                exposure,
                poison,
                cfg_variant,
                signals,
            },
        )
}

fn event_id(n: u8) -> Id {
    Id::from_u128(0x1000 + u128::from(n))
}

fn build_cfg(s: &Scenario) -> RiskConfig {
    let mut c = test_config();
    c.allow_short_hedges = s.allow_short;
    match s.cfg_variant {
        1 => {
            c.max_position_weight = 0.10;
            c.state.rumor.max_increase_weight = 0.0;
            c.state.developing.max_increase_weight = 0.03;
            c.state.confirmed.max_increase_weight = 0.08;
            c.max_event_fraction = 0.05;
            c.max_orders_per_hour = 3;
        }
        2 => {
            c.max_daily_turnover = 0.05;
            c.max_group_weight.insert("bist".into(), 0.15);
            c.max_group_weight.insert("tefas".into(), 0.2);
            c.cash_reserve_fraction = 0.1;
        }
        _ => {}
    }
    c.validate().expect("generated config must be valid");
    c
}

fn build_portfolio(s: &Scenario, ev: Id) -> PortfolioSnapshot {
    let px = sample_prices();
    let mut positions = vec![];
    let mut exposure = vec![];
    for (i, (sym, max)) in HOLDABLE.iter().enumerate() {
        let f = s.holdings[i];
        if f == 0.0 {
            continue;
        }
        let q = if *sym == "US100" {
            if s.allow_short && f > 0.5 {
                -max * f
            } else {
                continue;
            }
        } else {
            max * f
        };
        let fx = if *sym == "US100" { 43.0 } else { 1.0 };
        positions.push(Position {
            symbol: sym.to_string(),
            quantity: q,
            avg_price: px[sym],
            market_price: px[sym],
            market_value: q * px[sym] * fx,
        });
        if s.exposure[i] > 0.3 {
            exposure.push(EventExposure {
                event_id: ev,
                symbol: sym.to_string(),
                quantity: q * s.exposure[i],
            });
        }
    }
    let equity = s.cash + positions.iter().map(|p| p.market_value).sum::<f64>();
    let mut pf = PortfolioSnapshot {
        at: t0(),
        base_currency: "TRY".into(),
        cash: s.cash,
        positions,
        equity,
        event_exposure: exposure,
        open_orders: 0,
    };
    let bad = [f64::NAN, f64::INFINITY, f64::NEG_INFINITY][usize::from(s.poison) % 3];
    match s.poison {
        1 => pf.equity = bad,
        2 => pf.cash = bad,
        3 => {
            if let Some(p) = pf.positions.first_mut() {
                p.market_value = bad
            } else {
                pf.cash = bad
            }
        }
        4 => {
            if let Some(e) = pf.event_exposure.first_mut() {
                e.quantity = bad
            } else {
                pf.equity = bad
            }
        }
        _ => {}
    }
    pf
}

fn build_engine(s: &Scenario) -> (Harness, Arc<AssetUniverse>) {
    let cal = Arc::new(FixedCalendar::all_open());
    cal.set_closed(Venue::Bist, s.closed[0]);
    cal.set_closed(Venue::Tefas, s.closed[1]);
    cal.set_closed(Venue::CmeGlobex, s.closed[2]);
    let clock = Arc::new(SimClock::new(t0()));
    let md = Arc::new(sample_market_data(t0()));
    let universe = Arc::new(sample_universe());
    let engine = RiskEngine::new(
        build_cfg(s),
        universe.clone(),
        md.clone(),
        cal.clone(),
        clock.clone(),
    )
    .unwrap();
    match s.mode {
        1 => engine.set_mode(TradingMode::ReduceOnly, "prop"),
        2 => engine.set_mode(TradingMode::Halted, "prop"),
        _ => {}
    }
    (
        Harness {
            engine,
            clock,
            md,
            cal,
        },
        universe,
    )
}

fn make_signal(sp: &SigSpec) -> Signal {
    let state = [
        EventState::Rumor,
        EventState::Developing,
        EventState::Confirmed,
        EventState::Debunked,
    ][usize::from(sp.state)];
    let dir = if sp.bullish {
        Direction::Bullish
    } else {
        Direction::Bearish
    };
    let conf = if sp.nan_conf { f64::NAN } else { sp.confidence };
    let mut s = at_core::testkit::sample_signal(
        SYMBOLS[sp.symbol],
        dir,
        state,
        conf,
        t0() - Duration::seconds(sp.age_secs),
    );
    s.event_id = event_id(sp.event);
    s.urgency = if sp.urgent {
        Urgency::Urgent
    } else {
        Urgency::Normal
    };
    s.catalyst = CATALYSTS[sp.catalyst];
    s
}

fn fx(sym: &str) -> f64 {
    if sym == "US100" {
        43.0
    } else {
        1.0
    }
}

fn notional(i: &OrderIntent) -> f64 {
    i.quantity * i.reference_price * fx(&i.symbol)
}

/// Comparable projection of a decision (ids excluded).
type Normalised = (
    Verdict,
    Vec<String>,
    Vec<(String, bool, String)>,
    Vec<String>,
);

fn normalise(d: &RiskDecision) -> Normalised {
    (
        d.verdict,
        d.reasons.clone(),
        d.checks
            .iter()
            .map(|c| (c.name.clone(), c.passed, c.detail.clone()))
            .collect(),
        d.intents
            .iter()
            .map(|i| {
                format!(
                    "{}|{:?}|{}|{:?}|{:?}|{}|{:?}|{:?}|{}|{}",
                    i.symbol,
                    i.side,
                    i.quantity,
                    i.kind,
                    i.urgency,
                    i.reference_price,
                    i.limit_price,
                    i.not_before,
                    i.expires_at,
                    i.created_at
                )
            })
            .collect(),
    )
}

fn check_decision(
    d: &RiskDecision,
    sig: &Signal,
    pf: &PortfolioSnapshot,
    cfg: &RiskConfig,
    universe: &AssetUniverse,
    mode: TradingMode,
    now: Timestamp,
) -> Result<(), TestCaseError> {
    // Shape: verdict and intents agree, and every decision explains itself.
    prop_assert!(!d.checks.is_empty());
    prop_assert_eq!(d.intents.is_empty(), d.verdict == Verdict::Rejected);
    if d.verdict == Verdict::Rejected {
        prop_assert!(!d.reasons.is_empty());
    }
    prop_assert_eq!(d.signal_id, Some(sig.id));

    // Mode.
    if mode == TradingMode::Halted {
        prop_assert!(d.intents.is_empty(), "Halted produced intents");
    }
    if mode == TradingMode::ReduceOnly {
        for i in &d.intents {
            prop_assert!(
                matches!(i.kind, IntentKind::Reduce | IntentKind::Unwind),
                "ReduceOnly yielded {:?}",
                i.kind
            );
        }
        prop_assert!(
            d.intents.iter().all(|i| i.kind != IntentKind::Unwind),
            "no hedge, so no hedge unwind in ReduceOnly"
        );
    }
    // Rumor never increases, rotates or hedges, and never buys.
    if sig.event_state == EventState::Rumor {
        for i in &d.intents {
            prop_assert_eq!(i.kind, IntentKind::Reduce);
            prop_assert_eq!(i.side, Side::Sell);
        }
    }
    // Debunked / NaN-confidence / bad portfolios never trade.
    if sig.event_state == EventState::Debunked || !sig.confidence.is_finite() {
        prop_assert!(d.intents.is_empty());
    }
    if !(pf.equity.is_finite() && pf.equity > 0.0) || !pf.cash.is_finite() {
        prop_assert!(d.intents.is_empty());
    }
    // Bearish signals only ever sell (reduce) the signalled symbol; buys are rotations or hedge lifts.
    if sig.direction == Direction::Bearish {
        for i in &d.intents {
            if i.symbol == sig.symbol {
                prop_assert_eq!(i.side, Side::Sell);
                prop_assert_eq!(i.kind, IntentKind::Reduce);
            }
        }
    }

    // Per-intent invariants.
    let mut sells: BTreeMap<&str, f64> = BTreeMap::new();
    let mut reduce_sells: BTreeMap<&str, f64> = BTreeMap::new();
    let mut buys = 0.0;
    let mut sell_notional = 0.0;
    let mut increase_notional = 0.0;
    for i in &d.intents {
        let a = universe.get(&i.symbol).expect("intent symbol in universe");
        prop_assert!(a.tradeable);
        prop_assert!(
            i.quantity.is_finite() && i.quantity > 0.0,
            "qty {}",
            i.quantity
        );
        prop_assert!(i.quantity >= a.min_qty - 1e-12);
        let lots = i.quantity / a.lot_size;
        prop_assert!(
            (lots - lots.round()).abs() < 1e-6,
            "{} not a multiple of lot {}",
            i.quantity,
            a.lot_size
        );
        prop_assert!(i.reference_price.is_finite() && i.reference_price > 0.0);
        if a.venue == Venue::Tefas {
            prop_assert!(i.limit_price.is_none(), "TEFAS intents carry no limit");
        } else {
            let lim = i.limit_price.expect("limit price set off TEFAS");
            prop_assert!(lim.is_finite() && lim > 0.0);
            match i.side {
                Side::Buy => prop_assert!(lim > i.reference_price),
                Side::Sell => prop_assert!(lim < i.reference_price),
            }
        }
        prop_assert_eq!(i.decision_id, d.id);
        prop_assert_eq!(i.created_at, now);
        if let Some(nb) = i.not_before {
            prop_assert!(nb >= now, "not_before {nb} < now {now}");
            prop_assert!(i.expires_at > nb);
        }
        prop_assert!(i.expires_at > now);
        match i.side {
            Side::Sell => {
                *sells.entry(i.symbol.as_str()).or_default() += i.quantity;
                if matches!(i.kind, IntentKind::Reduce | IntentKind::Unwind) {
                    *reduce_sells.entry(i.symbol.as_str()).or_default() += i.quantity;
                }
                sell_notional += notional(i);
            }
            Side::Buy => buys += notional(i),
        }
        if i.kind == IntentKind::Increase {
            increase_notional += notional(i);
        }
        // Scheduled intents wait for open markets: an immediate intent only on an open venue.
        if i.not_before.is_none() {
            prop_assert!(matches!(
                i.kind,
                IntentKind::Reduce | IntentKind::Increase | IntentKind::Rotate | IntentKind::Hedge
            ));
        }
    }
    // Never sell more than held (reductions); with shorting disabled, never sell more than held at all.
    for (sym, q) in &reduce_sells {
        prop_assert!(
            *q <= pf.quantity(sym).max(0.0) + 1e-9,
            "sold {q} of {sym}, held {}",
            pf.quantity(sym)
        );
    }
    if !cfg.allow_short_hedges {
        for (sym, q) in &sells {
            prop_assert!(*q <= pf.quantity(sym).max(0.0) + 1e-9);
        }
    }
    // No leverage: buys are funded by cash plus the sale proceeds of the same decision.
    prop_assert!(
        buys <= pf.cash.max(0.0) + sell_notional + 1e-6 * (1.0 + sell_notional),
        "buys {buys} cash {} sells {sell_notional}",
        pf.cash
    );
    prop_assert!(increase_notional <= pf.cash.max(0.0) + 1e-6);

    // Concentration limits after the trade (risk-adding legs only).
    let adding: Vec<&OrderIntent> = d
        .intents
        .iter()
        .filter(|i| {
            matches!(
                i.kind,
                IntentKind::Increase | IntentKind::Rotate | IntentKind::Hedge
            )
        })
        .collect();
    if !adding.is_empty() && pf.equity > 0.0 {
        let mut values: BTreeMap<String, f64> = pf
            .positions
            .iter()
            .map(|p| (p.symbol.clone(), p.market_value))
            .collect();
        let mut event_value: f64 = pf
            .exposure_for_event(sig.event_id)
            .filter_map(|e| {
                let p = pf.position(&e.symbol)?;
                (p.quantity.signum() == e.quantity.signum()).then(|| {
                    e.quantity.abs().min(p.quantity.abs()) * (p.market_value / p.quantity).abs()
                })
            })
            .sum();
        for i in &adding {
            let n = notional(i);
            *values.entry(i.symbol.clone()).or_default() += i.side.sign() * n;
            event_value += n;
        }
        let eps = 1e-6 * pf.equity;
        for i in &adding {
            let v = values[&i.symbol].abs();
            prop_assert!(
                v <= cfg.max_position_weight * pf.equity + eps,
                "{} weight {} > cap",
                i.symbol,
                v / pf.equity
            );
        }
        for (g, cap) in &cfg.max_group_weight {
            if adding.iter().any(|i| {
                universe
                    .get(&i.symbol)
                    .is_some_and(|a| a.groups.contains(g))
            }) {
                let gross: f64 = universe
                    .in_group(g)
                    .map(|a| values.get(&a.symbol).copied().unwrap_or(0.0).abs())
                    .sum();
                prop_assert!(
                    gross <= cap * pf.equity + eps,
                    "group {g} gross {gross} > cap"
                );
            }
        }
        prop_assert!(
            event_value <= cfg.max_event_fraction * pf.equity + eps,
            "event exposure {event_value}"
        );
    }
    Ok(())
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 400, ..ProptestConfig::default() })]

    #[test]
    fn decision_invariants_hold(s in scenario()) {
        let (h, universe) = build_engine(&s);
        let ev = event_id(0);
        let pf = build_portfolio(&s, ev);
        let cfg = h.engine.config().clone();
        for sp in &s.signals {
            let mut signal = make_signal(sp);
            // the portfolio's attributed exposure belongs to this signal's event
            let pf_for = {
                let mut p = pf.clone();
                for e in &mut p.event_exposure { e.event_id = signal.event_id; }
                p
            };
            signal.id = new_id();
            let mode = h.engine.mode();
            let d = h.engine.evaluate(&signal, &pf_for);
            check_decision(&d, &signal, &pf_for, &cfg, &universe, mode, h.clock.now())?;
        }
    }

    #[test]
    fn identical_inputs_give_identical_outputs(s in scenario()) {
        let (h1, _) = build_engine(&s);
        let (h2, _) = build_engine(&s);
        let pf = build_portfolio(&s, event_id(0));
        for sp in &s.signals {
            let signal = make_signal(sp);
            let a = h1.engine.evaluate(&signal, &pf);
            let b = h2.engine.evaluate(&signal, &pf);
            prop_assert_eq!(normalise(&a), normalise(&b));
        }
    }

    #[test]
    fn an_acted_on_signal_is_never_acted_on_twice(s in scenario()) {
        let (h, _) = build_engine(&s);
        let pf = build_portfolio(&s, event_id(0));
        for sp in &s.signals {
            let signal = make_signal(sp);
            let first = h.engine.evaluate(&signal, &pf);
            let mut again = signal.clone();
            again.id = new_id();
            let second = h.engine.evaluate(&again, &pf);
            if !first.intents.is_empty() {
                prop_assert_eq!(second.verdict, Verdict::Rejected);
                prop_assert!(second.intents.is_empty());
            }
        }
    }

    #[test]
    fn debunk_unwinds_are_bounded_by_exposure_and_holdings(s in scenario()) {
        let (h, universe) = build_engine(&s);
        let ev = event_id(1);
        let mut pf = build_portfolio(&s, ev);
        for e in &mut pf.event_exposure { e.event_id = ev; }
        let mut event = at_core::testkit::sample_event(EventState::Debunked, t0());
        event.id = ev;
        let update = EventUpdate {
            id: new_id(), at: t0(), event, change: EventChange::StateChanged { from: EventState::Developing },
            trigger_item: at_core::testkit::raw_item("o", SourceKind::Official, "x", "x", t0()),
        };
        let mode = h.engine.mode();
        if let Some(d) = h.engine.on_event_update(&update, &pf) {
            prop_assert_eq!(d.intents.is_empty(), d.verdict == Verdict::Rejected);
            if mode == TradingMode::Halted { prop_assert!(d.intents.is_empty()); }
            let now = h.clock.now();
            for i in &d.intents {
                prop_assert_eq!(i.kind, IntentKind::Unwind);
                prop_assert!(i.quantity > 0.0 && i.quantity.is_finite());
                let held = pf.quantity(&i.symbol);
                let exp: f64 = pf.exposure_for_event(ev).filter(|e| e.symbol == i.symbol).map(|e| e.quantity).sum();
                // reverse side of the attribution, never beyond the exposure or the holding
                prop_assert_eq!(i.side, if exp > 0.0 { Side::Sell } else { Side::Buy });
                prop_assert!(i.quantity <= exp.abs() + 1e-9);
                prop_assert!(i.quantity <= held.abs() + 1e-9);
                let a = universe.get(&i.symbol).unwrap();
                let lots = i.quantity / a.lot_size;
                prop_assert!((lots - lots.round()).abs() < 1e-6);
                if let Some(nb) = i.not_before { prop_assert!(nb >= now); }
            }
        }
    }

    #[test]
    fn breaker_trips_iff_the_day_drawdown_exceeds_the_limit(
        equities in prop::collection::vec(500_000.0..1_500_000.0f64, 1..30),
    ) {
        let h = default_harness();
        let mut hwm = 0.0f64;
        let mut worst = 0.0f64;
        for (k, eq) in equities.iter().enumerate() {
            hwm = hwm.max(*eq);
            worst = worst.max((hwm - eq) / hwm);
            let mut p = pf();
            p.equity = *eq;
            p.at = t0() + Duration::minutes(k as i64); // 12:00..12:29 Istanbul: one trading day
            h.engine.on_snapshot(&p);
        }
        if worst > 0.03 + 1e-9 {
            prop_assert_ne!(h.engine.mode(), TradingMode::Normal);
        }
        if worst < 0.03 - 1e-9 {
            prop_assert_eq!(h.engine.mode(), TradingMode::Normal);
        }
    }
}

/// Guard against vacuous properties: the generator must actually reach every kind of intent.
#[test]
fn generator_reaches_every_intent_kind_and_every_verdict() {
    use proptest::test_runner::{Config, RngAlgorithm, TestRng, TestRunner};
    let kinds = std::cell::RefCell::new(BTreeMap::<String, usize>::new());
    let verdicts = std::cell::RefCell::new(BTreeMap::<String, usize>::new());
    // Fixed seed: this guard measures generator coverage, so it must not depend on luck.
    // Hedges are rare (they need a closed venue, an open proxy and enough size to round to a
    // lot), so a random seed with a few hundred cases misses them about one run in five.
    let mut runner = TestRunner::new_with_rng(
        Config {
            cases: 2_000,
            ..Config::default()
        },
        TestRng::deterministic_rng(RngAlgorithm::ChaCha),
    );
    runner
        .run(&scenario(), |s| {
            let (h, _) = build_engine(&s);
            let pf = build_portfolio(&s, event_id(0));
            for sp in &s.signals {
                let d = h.engine.evaluate(&make_signal(sp), &pf);
                *verdicts
                    .borrow_mut()
                    .entry(format!("{:?}", d.verdict))
                    .or_default() += 1;
                for i in &d.intents {
                    *kinds
                        .borrow_mut()
                        .entry(format!("{:?}", i.kind))
                        .or_default() += 1;
                }
            }
            Ok(())
        })
        .unwrap();
    let (kinds, verdicts) = (kinds.into_inner(), verdicts.into_inner());
    for k in ["Reduce", "Increase", "Rotate", "Hedge", "Unwind"] {
        assert!(
            kinds.get(k).copied().unwrap_or(0) > 0,
            "generator never produced {k}: {kinds:?}"
        );
    }
    for v in ["Approved", "Modified", "Rejected"] {
        assert!(
            verdicts.get(v).copied().unwrap_or(0) > 0,
            "generator never produced {v}: {verdicts:?}"
        );
    }
}
