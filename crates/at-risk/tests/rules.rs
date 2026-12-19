//! One test (or a few) per rule of the evaluation order, plus debunk and breaker behaviour.

#![allow(clippy::field_reassign_with_default)]

mod common;

use at_core::testkit::{sample_universe, t0};
use at_core::*;
use at_risk::RiskConfig;
use chrono::Duration;
use common::*;

// ---- 1. mode -------------------------------------------------------------------------------

#[test]
fn halted_rejects_everything() {
    let h = default_harness();
    h.engine.set_mode(TradingMode::Halted, "kill switch");
    for dir in [Direction::Bullish, Direction::Bearish] {
        let d = h
            .engine
            .evaluate(&sig("THYAO", dir, EventState::Confirmed, 1.0), &pf());
        assert_eq!(d.verdict, Verdict::Rejected);
        assert!(d.intents.is_empty());
        assert!(!check(&d, "mode").passed);
        assert!(d.reasons[0].contains("halted"));
    }
}

#[test]
fn reduce_only_rejects_bullish_and_keeps_only_reductions_for_bearish() {
    let h = default_harness();
    h.engine.set_mode(TradingMode::ReduceOnly, "test");
    let d = h.engine.evaluate(
        &sig("ASELS", Direction::Bullish, EventState::Confirmed, 1.0),
        &pf(),
    );
    assert_eq!(d.verdict, Verdict::Rejected);
    let d = h.engine.evaluate(
        &sig("THYAO", Direction::Bearish, EventState::Confirmed, 1.0),
        &pf(),
    );
    assert_eq!(d.verdict, Verdict::Approved);
    assert_eq!(
        d.intents.len(),
        1,
        "rotation must be suppressed: {:#?}",
        d.intents
    );
    assert_eq!(d.intents[0].kind, IntentKind::Reduce);
    assert!(check(&d, "rotation").detail.contains("forbids"));
}

#[test]
fn set_mode_roundtrip() {
    let h = default_harness();
    assert_eq!(h.engine.mode(), TradingMode::Normal);
    h.engine.set_mode(TradingMode::Halted, "x");
    assert_eq!(h.engine.mode(), TradingMode::Halted);
    h.engine.set_mode(TradingMode::Normal, "resume");
    assert_eq!(h.engine.mode(), TradingMode::Normal);
}

// ---- inputs --------------------------------------------------------------------------------

#[test]
fn garbage_inputs_are_rejected_not_computed() {
    let h = default_harness();
    for conf in [f64::NAN, -0.1, 1.1, f64::INFINITY] {
        let d = h.engine.evaluate(
            &sig("THYAO", Direction::Bearish, EventState::Confirmed, conf),
            &pf(),
        );
        assert_eq!(d.verdict, Verdict::Rejected, "conf {conf}");
    }
    let mut bad = pf();
    bad.equity = 0.0;
    assert_eq!(
        h.engine
            .evaluate(
                &sig("THYAO", Direction::Bearish, EventState::Confirmed, 1.0),
                &bad
            )
            .verdict,
        Verdict::Rejected
    );
    let mut bad = pf();
    bad.positions[2].market_value = f64::NAN;
    assert_eq!(
        h.engine
            .evaluate(
                &sig("THYAO", Direction::Bearish, EventState::Confirmed, 1.0),
                &bad
            )
            .verdict,
        Verdict::Rejected
    );
    let mut bad = pf();
    bad.base_currency = "USD".into();
    assert_eq!(
        h.engine
            .evaluate(
                &sig("THYAO", Direction::Bearish, EventState::Confirmed, 1.0),
                &bad
            )
            .verdict,
        Verdict::Rejected
    );
    let mut bad = pf();
    bad.cash = f64::INFINITY;
    assert_eq!(
        h.engine
            .evaluate(
                &sig("THYAO", Direction::Bearish, EventState::Confirmed, 1.0),
                &bad
            )
            .verdict,
        Verdict::Rejected
    );
}

// ---- 2. staleness --------------------------------------------------------------------------

#[test]
fn stale_normal_and_urgent_signals_are_rejected() {
    let h = default_harness();
    let mut s = sig("THYAO", Direction::Bearish, EventState::Confirmed, 1.0);
    s.created_at = t0() - Duration::seconds(1801);
    assert_eq!(h.engine.evaluate(&s, &pf()).verdict, Verdict::Rejected);
    s.created_at = t0() - Duration::seconds(1799);
    assert_eq!(h.engine.evaluate(&s, &pf()).verdict, Verdict::Approved);

    let mut u = sig("ASELS", Direction::Bullish, EventState::Confirmed, 1.0);
    u.urgency = Urgency::Urgent;
    u.created_at = t0() - Duration::seconds(121);
    let d = h.engine.evaluate(&u, &pf());
    assert_eq!(d.verdict, Verdict::Rejected);
    assert!(check(&d, "staleness").detail.contains("121"));
    u.created_at = t0() - Duration::seconds(119);
    u.event_id = new_id();
    assert_eq!(h.engine.evaluate(&u, &pf()).verdict, Verdict::Approved);
}

#[test]
fn signal_from_the_future_is_rejected() {
    let h = default_harness();
    let mut s = sig("THYAO", Direction::Bearish, EventState::Confirmed, 1.0);
    s.created_at = t0() + Duration::minutes(10);
    assert_eq!(h.engine.evaluate(&s, &pf()).verdict, Verdict::Rejected);
}

// ---- 3. idempotency ------------------------------------------------------------------------

#[test]
fn duplicate_event_symbol_state_direction_is_rejected() {
    let h = default_harness();
    let s1 = sig("THYAO", Direction::Bearish, EventState::Developing, 0.8);
    let mut s2 = sig("THYAO", Direction::Bearish, EventState::Developing, 0.9);
    s2.event_id = s1.event_id;
    assert_eq!(h.engine.evaluate(&s1, &pf()).verdict, Verdict::Approved);
    let d = h.engine.evaluate(&s2, &pf());
    assert_eq!(d.verdict, Verdict::Rejected);
    assert!(!check(&d, "idempotency").passed);
    // same event, different state is a new key
    let mut s3 = s2.clone();
    s3.event_state = EventState::Confirmed;
    s3.id = new_id();
    assert!(check(&h.engine.evaluate(&s3, &pf()), "idempotency").passed);
}

#[test]
fn rejected_signal_does_not_consume_its_idempotency_key() {
    let h = default_harness();
    let s = sig("ASELS", Direction::Bearish, EventState::Confirmed, 1.0); // not held -> rejected
    assert_eq!(h.engine.evaluate(&s, &pf()).verdict, Verdict::Rejected);
    let d = h.engine.evaluate(&s, &pf());
    assert!(
        check(&d, "idempotency").passed,
        "a rejected signal must not be recorded as acted on"
    );
}

// ---- 4. asset and quote --------------------------------------------------------------------

#[test]
fn unknown_and_untradeable_assets_are_rejected() {
    let h = default_harness();
    let d = h.engine.evaluate(
        &sig("DOGE", Direction::Bullish, EventState::Confirmed, 1.0),
        &pf(),
    );
    assert_eq!(d.verdict, Verdict::Rejected);
    assert!(!check(&d, "asset").passed);

    let mut assets: Vec<Asset> = sample_universe().iter().cloned().collect();
    for a in &mut assets {
        if a.symbol == "ASELS" {
            a.tradeable = false;
        }
    }
    let u = std::sync::Arc::new(AssetUniverse::new("TRY", assets).unwrap());
    let e = at_risk::RiskEngine::new(
        test_config(),
        u,
        h.md.clone(),
        h.cal.clone(),
        h.clock.clone(),
    )
    .unwrap();
    let d = e.evaluate(
        &sig("ASELS", Direction::Bullish, EventState::Confirmed, 1.0),
        &pf(),
    );
    assert!(d.reasons.iter().any(|r| r.contains("not tradeable")));
}

#[test]
fn missing_stale_and_garbage_quotes_are_rejected() {
    let h = default_harness();
    h.md.update_quote(Quote {
        symbol: "ASELS".into(),
        bid: None,
        ask: None,
        last: f64::NAN,
        at: t0(),
    });
    let d = h.engine.evaluate(
        &sig("ASELS", Direction::Bullish, EventState::Confirmed, 1.0),
        &pf(),
    );
    assert!(!check(&d, "quote").passed);
    h.md.update_quote(Quote {
        symbol: "ASELS".into(),
        bid: None,
        ask: None,
        last: 0.0,
        at: t0(),
    });
    assert_eq!(
        h.engine
            .evaluate(
                &sig("ASELS", Direction::Bullish, EventState::Confirmed, 1.0),
                &pf()
            )
            .verdict,
        Verdict::Rejected
    );

    // stale while open
    h.md.set_price("ASELS", 150.0, t0() - Duration::seconds(901));
    let d = h.engine.evaluate(
        &sig("ASELS", Direction::Bullish, EventState::Confirmed, 1.0),
        &pf(),
    );
    assert!(check(&d, "quote").detail.contains("901"));
    // the same quote is acceptable once the venue is closed (last quote regardless of age)
    h.cal.set_closed(Venue::Bist, true);
    let d = h.engine.evaluate(
        &sig("ASELS", Direction::Bullish, EventState::Confirmed, 1.0),
        &pf(),
    );
    assert_eq!(d.verdict, Verdict::Approved, "{:#?}", d.checks);
}

#[test]
fn foreign_asset_needs_a_fresh_fx_quote() {
    let mut cfg = test_config();
    cfg.max_event_fraction = 0.5;
    let h = harness(cfg);
    // US100 costs 903k TRY per contract
    let d = h.engine.evaluate(
        &sig("US100", Direction::Bullish, EventState::Confirmed, 1.0),
        &pf(),
    );
    assert_eq!(d.verdict, Verdict::Approved, "{:#?}", d.checks);
    let i = intent(&d, IntentKind::Increase, "US100");
    assert_eq!(i.reference_price, 21_000.0);
    // US100 is quoted in USD: base unit price 903,000
    h.md.set_price("USDTRY", 43.0, t0() - Duration::hours(3));
    let mut s = sig("US100", Direction::Bullish, EventState::Confirmed, 1.0);
    s.event_id = new_id();
    let d = h.engine.evaluate(&s, &pf());
    assert_eq!(d.verdict, Verdict::Rejected);
    assert!(d.reasons[0].contains("USDTRY"));
}

// ---- 5. state policy -----------------------------------------------------------------------

#[test]
fn rumor_cannot_increase_and_needs_high_confidence_to_reduce() {
    let h = default_harness();
    let d = h.engine.evaluate(
        &sig("ASELS", Direction::Bullish, EventState::Rumor, 1.0),
        &pf(),
    );
    assert_eq!(d.verdict, Verdict::Rejected);
    assert!(check(&d, "state_policy")
        .detail
        .contains("may not be increased"));
    let d = h.engine.evaluate(
        &sig("THYAO", Direction::Bearish, EventState::Rumor, 0.59),
        &pf(),
    );
    assert_eq!(d.verdict, Verdict::Rejected);
    let d = h.engine.evaluate(
        &sig("THYAO", Direction::Bearish, EventState::Rumor, 0.60),
        &pf(),
    );
    assert_eq!(d.verdict, Verdict::Approved);
    // rumor: reduce fraction 0.30 -> 500 * 0.3 * 0.6 = 90
    assert_eq!(intent(&d, IntentKind::Reduce, "THYAO").quantity, 90.0);
}

#[test]
fn developing_and_confirmed_thresholds() {
    let h = default_harness();
    assert_eq!(
        h.engine
            .evaluate(
                &sig("ASELS", Direction::Bullish, EventState::Developing, 0.49),
                &pf()
            )
            .verdict,
        Verdict::Rejected
    );
    assert_eq!(
        h.engine
            .evaluate(
                &sig("ASELS", Direction::Bullish, EventState::Developing, 0.5),
                &pf()
            )
            .verdict,
        Verdict::Approved
    );
    assert_eq!(
        h.engine
            .evaluate(
                &sig("TUPRS", Direction::Bullish, EventState::Confirmed, 0.39),
                &pf()
            )
            .verdict,
        Verdict::Rejected
    );
    assert_eq!(
        h.engine
            .evaluate(
                &sig("TUPRS", Direction::Bullish, EventState::Confirmed, 0.4),
                &pf()
            )
            .verdict,
        Verdict::Approved
    );
}

#[test]
fn debunked_signal_is_rejected() {
    let h = default_harness();
    let d = h.engine.evaluate(
        &sig("THYAO", Direction::Bearish, EventState::Debunked, 1.0),
        &pf(),
    );
    assert_eq!(d.verdict, Verdict::Rejected);
    assert!(check(&d, "state_policy").detail.contains("Debunked"));
}

// ---- 6. sizing -----------------------------------------------------------------------------

#[test]
fn bearish_reduces_held_times_fraction_times_confidence() {
    let h = default_harness();
    let d = h.engine.evaluate(
        &sig("THYAO", Direction::Bearish, EventState::Developing, 1.0),
        &pf(),
    );
    assert_eq!(intent(&d, IntentKind::Reduce, "THYAO").quantity, 300.0); // 500 * 0.6 * 1.0
    let d = h.engine.evaluate(
        &sig("XAUTRY_G", Direction::Bearish, EventState::Confirmed, 0.5),
        &pf(),
    );
    assert_eq!(intent(&d, IntentKind::Reduce, "XAUTRY_G").quantity, 10.0); // 20 * 1.0 * 0.5
    assert!(check(&d, "sizing").detail.contains("held 20"));
}

#[test]
fn bearish_on_unheld_asset_is_rejected_no_shorting() {
    let h = default_harness();
    let d = h.engine.evaluate(
        &sig("ASELS", Direction::Bearish, EventState::Confirmed, 1.0),
        &pf(),
    );
    assert_eq!(d.verdict, Verdict::Rejected);
    assert!(d.reasons[0].contains("shorting disabled"));
    // even with hedges enabled the asset itself is never shorted
    let mut cfg = test_config();
    cfg.allow_short_hedges = true;
    let h = harness(cfg);
    assert_eq!(
        h.engine
            .evaluate(
                &sig("ASELS", Direction::Bearish, EventState::Confirmed, 1.0),
                &pf()
            )
            .verdict,
        Verdict::Rejected
    );
}

#[test]
fn reduction_that_rounds_to_zero_is_rejected() {
    let h = default_harness();
    let p = pf_with(&[("THYAO", 1.0)], 1_000_000.0);
    let d = h.engine.evaluate(
        &sig("THYAO", Direction::Bearish, EventState::Rumor, 0.6),
        &p,
    );
    assert_eq!(d.verdict, Verdict::Rejected);
    assert!(check(&d, "sizing").detail.contains("rounds to zero"));
}

#[test]
fn bullish_buys_weight_times_confidence_of_equity() {
    let h = default_harness();
    let d = h.engine.evaluate(
        &sig("ASELS", Direction::Bullish, EventState::Confirmed, 0.5),
        &pf(),
    );
    assert_eq!(d.verdict, Verdict::Approved);
    // 8% * 0.5 * 1.55m = 62,000 at 150 * 1.01 = 151.5 per unit -> 409 lots
    let i = intent(&d, IntentKind::Increase, "ASELS");
    assert_eq!(i.quantity, 409.0);
    assert_eq!(i.side, Side::Buy);
}

#[test]
fn bullish_is_limited_by_cash_no_leverage() {
    let h = default_harness();
    let p = pf_with(&[("XAUTRY_G", 20.0)], 40_000.0); // equity 150k, reserve 3k
    let d = h.engine.evaluate(
        &sig("BTCTRY", Direction::Bullish, EventState::Confirmed, 1.0),
        &p,
    );
    // target 8% * 150k = 12k < cash room 37k: fits, no clipping
    assert_eq!(d.verdict, Verdict::Approved);
    let p = pf_with(&[("XAUTRY_G", 300.0)], 20_000.0); // equity 1.67m, reserve 33.4k > cash
    let d = h.engine.evaluate(
        &sig("TUPRS", Direction::Bullish, EventState::Confirmed, 1.0),
        &p,
    );
    assert_eq!(d.verdict, Verdict::Rejected, "{:#?}", d.checks);
    assert!(!check(&d, "sizing.cash").passed);
    // some cash above the reserve: clipped to what is left
    let p = pf_with(&[("XAUTRY_G", 300.0)], 60_000.0); // equity 1.71m, reserve 34.2k, room 25.8k
    let d = h.engine.evaluate(
        &sig("TUPRS", Direction::Bullish, EventState::Confirmed, 1.0),
        &p,
    );
    assert_eq!(d.verdict, Verdict::Modified, "{:#?}", d.checks);
    let i = intent(&d, IntentKind::Increase, "TUPRS");
    assert!(i.quantity * i.limit_price.unwrap() <= 25_800.0 + 1e-6);
    assert_eq!(i.quantity, 127.0); // 25,800 / (200 * 1.01)
}

// ---- 7. limits -----------------------------------------------------------------------------

#[test]
fn position_weight_clips() {
    let mut cfg = test_config();
    cfg.max_position_weight = 0.14; // cap 217k; THYAO already 150k
    cfg.state.confirmed.max_increase_weight = 0.08;
    let h = harness(cfg);
    let d = h.engine.evaluate(
        &sig("THYAO", Direction::Bullish, EventState::Confirmed, 1.0),
        &pf(),
    );
    assert_eq!(d.verdict, Verdict::Modified);
    // room 67,000 / 303 = 221.1
    assert_eq!(intent(&d, IntentKind::Increase, "THYAO").quantity, 221.0);
    assert!(check(&d, "limit.position_weight").detail.contains("CLIPS"));
    assert!(d.reasons.iter().any(|r| r.contains("clipped")));
}

#[test]
fn position_over_cap_rejects_increase() {
    let mut cfg = test_config();
    cfg.max_position_weight = 0.09; // THYAO is ~9.7%
    cfg.state.confirmed.max_increase_weight = 0.08;
    cfg.state.developing.max_increase_weight = 0.03;
    let h = harness(cfg);
    let d = h.engine.evaluate(
        &sig("THYAO", Direction::Bullish, EventState::Confirmed, 1.0),
        &pf(),
    );
    assert_eq!(d.verdict, Verdict::Rejected);
    assert!(!check(&d, "limit.position_weight").passed);
}

#[test]
fn group_weight_clips() {
    let mut cfg = test_config();
    cfg.max_group_weight.insert("bist".into(), 0.12); // cap 186k, THYAO 150k -> room 36k
    let h = harness(cfg);
    let d = h.engine.evaluate(
        &sig("ASELS", Direction::Bullish, EventState::Confirmed, 1.0),
        &pf(),
    );
    assert_eq!(d.verdict, Verdict::Modified);
    assert_eq!(intent(&d, IntentKind::Increase, "ASELS").quantity, 237.0); // 36,000 / 151.5
    assert!(check(&d, "limit.group_weight.bist")
        .detail
        .contains("CLIPS"));
}

#[test]
fn crypto_group_cap_applies_to_a_second_crypto() {
    let mut cfg = test_config();
    cfg.max_group_weight.insert("crypto".into(), 0.14); // cap 217k, BTC holds 200k
    let h = harness(cfg);
    let d = h.engine.evaluate(
        &sig("ETHTRY", Direction::Bullish, EventState::Confirmed, 1.0),
        &pf(),
    );
    assert_eq!(d.verdict, Verdict::Modified);
    let i = intent(&d, IntentKind::Increase, "ETHTRY");
    assert!(i.quantity * 150_000.0 * 1.01 <= 17_000.0 + 1e-6);
}

#[test]
fn event_exposure_clips_including_existing_attribution() {
    let mut cfg = test_config();
    cfg.max_event_fraction = 0.05; // 77.5k
    let h = harness(cfg);
    let s = sig("ASELS", Direction::Bullish, EventState::Confirmed, 1.0);
    let mut p = pf();
    p.event_exposure.push(EventExposure {
        event_id: s.event_id,
        symbol: "THYAO".into(),
        quantity: 100.0,
    }); // 30k
    let d = h.engine.evaluate(&s, &p);
    assert_eq!(d.verdict, Verdict::Modified);
    assert_eq!(intent(&d, IntentKind::Increase, "ASELS").quantity, 313.0); // 47,500 / 151.5
    assert!(check(&d, "limit.event_exposure").detail.contains("CLIPS"));
}

#[test]
fn event_exposure_of_other_events_is_ignored() {
    let mut cfg = test_config();
    cfg.max_event_fraction = 0.09;
    let h = harness(cfg);
    let mut p = pf();
    p.event_exposure.push(EventExposure {
        event_id: new_id(),
        symbol: "THYAO".into(),
        quantity: 500.0,
    });
    let d = h.engine.evaluate(
        &sig("ASELS", Direction::Bullish, EventState::Confirmed, 0.5),
        &p,
    );
    assert_eq!(d.verdict, Verdict::Approved);
}

#[test]
fn daily_turnover_clips_then_exhausts() {
    let mut cfg = test_config();
    cfg.max_daily_turnover = 0.05; // 77.5k
    let h = harness(cfg);
    let d = h.engine.evaluate(
        &sig("ASELS", Direction::Bullish, EventState::Confirmed, 1.0),
        &pf(),
    );
    assert_eq!(d.verdict, Verdict::Modified);
    let q = intent(&d, IntentKind::Increase, "ASELS").quantity;
    assert_eq!(q, 511.0); // 77,500 / 151.5
                          // 77,500 - 511 * 150 (reference notional) = 850 left: a 4-unit crumb at most
    let d2 = h.engine.evaluate(
        &sig("TUPRS", Direction::Bullish, EventState::Confirmed, 1.0),
        &pf(),
    );
    assert_eq!(d2.verdict, Verdict::Modified);
    assert!(intent(&d2, IntentKind::Increase, "TUPRS").quantity <= 4.0);
    let d3 = h.engine.evaluate(
        &sig("AKBNK", Direction::Bullish, EventState::Confirmed, 1.0),
        &pf(),
    );
    assert_eq!(d3.verdict, Verdict::Rejected, "crumb below one lot");
    assert!(d3
        .reasons
        .iter()
        .any(|r| r.contains("below one lot") || r.contains("turnover")));
    // next Istanbul day the budget is back
    later(&h, Duration::days(1));
    refresh(&h);
    let mut s = sig("TUPRS", Direction::Bullish, EventState::Confirmed, 1.0);
    s.created_at = h.clock.now();
    assert_ne!(h.engine.evaluate(&s, &pf()).verdict, Verdict::Rejected);
}

#[test]
fn reductions_are_never_throttled() {
    let mut cfg = test_config();
    cfg.max_daily_turnover = 0.01;
    cfg.max_orders_per_hour = 1;
    let h = harness(cfg);
    let mut s = sig("THYAO", Direction::Bearish, EventState::Confirmed, 1.0);
    s.catalyst = CatalystType::Corporate; // no rotation configured: isolate the reduction
    let d = h.engine.evaluate(&s, &pf());
    assert_eq!(d.verdict, Verdict::Approved, "{:#?}", d.checks);
    assert_eq!(intent(&d, IntentKind::Reduce, "THYAO").quantity, 500.0);
    assert!(check(&d, "limits").detail.contains("exempt"));
}

#[test]
fn orders_per_hour_limit_and_rolling_window() {
    let mut cfg = test_config();
    cfg.max_orders_per_hour = 2;
    let h = harness(cfg);
    for sym in ["ASELS", "TUPRS"] {
        assert_ne!(
            h.engine
                .evaluate(
                    &sig(sym, Direction::Bullish, EventState::Confirmed, 0.5),
                    &pf()
                )
                .verdict,
            Verdict::Rejected
        );
    }
    let d = h.engine.evaluate(
        &sig("AKBNK", Direction::Bullish, EventState::Confirmed, 0.5),
        &pf(),
    );
    assert_eq!(d.verdict, Verdict::Rejected);
    assert!(!check(&d, "limit.order_rate").passed);
    later(&h, Duration::minutes(61));
    refresh(&h);
    let mut s = sig("AKBNK", Direction::Bullish, EventState::Confirmed, 0.5);
    s.created_at = h.clock.now();
    assert_ne!(h.engine.evaluate(&s, &pf()).verdict, Verdict::Rejected);
}

#[test]
fn rotation_counts_against_the_order_limit() {
    let mut cfg = test_config();
    cfg.max_orders_per_hour = 1; // reduction takes the only slot, rotation must be dropped
    let h = harness(cfg);
    let d = h.engine.evaluate(
        &sig("THYAO", Direction::Bearish, EventState::Developing, 1.0),
        &pf(),
    );
    assert_eq!(d.verdict, Verdict::Modified);
    assert_eq!(d.intents.len(), 1);
    assert!(!check(&d, "rotation.XAUTRY_G").passed);
}

// ---- 8. cooldown ---------------------------------------------------------------------------

#[test]
fn cooldown_blocks_opposite_trade_unless_confirmed() {
    let h = default_harness();
    let d = h.engine.evaluate(
        &sig("THYAO", Direction::Bullish, EventState::Developing, 0.8),
        &pf(),
    );
    assert_eq!(d.verdict, Verdict::Approved);
    later(&h, Duration::hours(2));
    refresh(&h);
    let mut s = sig("THYAO", Direction::Bearish, EventState::Developing, 0.9);
    s.created_at = h.clock.now();
    let d = h.engine.evaluate(&s, &pf());
    assert_eq!(d.verdict, Verdict::Rejected);
    assert!(!check(&d, "cooldown").passed);
    let mut c = sig("THYAO", Direction::Bearish, EventState::Confirmed, 0.9);
    c.created_at = h.clock.now();
    assert_eq!(h.engine.evaluate(&c, &pf()).verdict, Verdict::Approved);
}

#[test]
fn cooldown_expires_after_the_window_and_ignores_same_direction() {
    let h = default_harness();
    h.engine.evaluate(
        &sig("THYAO", Direction::Bullish, EventState::Developing, 0.8),
        &pf(),
    );
    later(&h, Duration::hours(25));
    refresh(&h);
    let mut s = sig("THYAO", Direction::Bearish, EventState::Developing, 0.9);
    s.created_at = h.clock.now();
    assert_eq!(h.engine.evaluate(&s, &pf()).verdict, Verdict::Approved);
    // same direction right after is not a cooldown matter
    let mut again = sig("THYAO", Direction::Bearish, EventState::Developing, 0.9);
    again.created_at = h.clock.now();
    assert!(check(&h.engine.evaluate(&again, &pf()), "cooldown").passed);
}

// ---- 9. rotation ---------------------------------------------------------------------------

#[test]
fn geopolitical_reduction_rotates_half_into_gold() {
    let h = default_harness();
    let d = h.engine.evaluate(
        &sig("THYAO", Direction::Bearish, EventState::Developing, 1.0),
        &pf(),
    );
    assert_eq!(d.verdict, Verdict::Approved, "{:#?}", d.checks);
    assert_eq!(d.intents.len(), 2);
    let red = intent(&d, IntentKind::Reduce, "THYAO");
    assert_eq!(red.quantity, 300.0);
    assert_eq!(red.not_before, None);
    let rot = intent(&d, IntentKind::Rotate, "XAUTRY_G");
    // proceeds 90,000 * 0.5 = 45,000 at 5,500 * 1.01 = 5,555 -> 8.10 g
    assert_eq!(rot.quantity, 8.1);
    assert_eq!(rot.side, Side::Buy);
    // scheduled after the sale so that proceeds exist
    assert_eq!(rot.not_before, Some(t0() + Duration::seconds(30)));
    assert_eq!(
        rot.expires_at,
        t0() + Duration::seconds(30) + Duration::hours(24)
    );
}

#[test]
fn monetary_policy_rotates_everything_into_the_money_market_fund() {
    let h = default_harness();
    let mut s = sig("FUND_LTB", Direction::Bearish, EventState::Confirmed, 1.0);
    s.catalyst = CatalystType::MonetaryPolicy;
    let d = h.engine.evaluate(&s, &pf());
    assert_eq!(d.verdict, Verdict::Approved, "{:#?}", d.checks);
    assert_eq!(
        intent(&d, IntentKind::Reduce, "FUND_LTB").quantity,
        50_000.0
    );
    // proceeds 90,000 at 2.5 * 1.01
    assert_eq!(intent(&d, IntentKind::Rotate, "FUND_MM").quantity, 35_643.0);
}

#[test]
fn rumor_and_unconfigured_catalysts_do_not_rotate() {
    let h = default_harness();
    let d = h.engine.evaluate(
        &sig("THYAO", Direction::Bearish, EventState::Rumor, 0.9),
        &pf(),
    );
    assert_eq!(d.intents.len(), 1);
    assert!(check(&d, "rotation").detail.contains("below Developing"));
    let mut s = sig("XAUTRY_G", Direction::Bearish, EventState::Confirmed, 1.0);
    s.catalyst = CatalystType::Corporate;
    let d = h.engine.evaluate(&s, &pf());
    assert_eq!(d.intents.len(), 1);
    assert!(check(&d, "rotation")
        .detail
        .contains("no rotation configured"));
}

#[test]
fn rotation_obeys_limits_and_marks_modified() {
    let mut cfg = test_config();
    cfg.max_event_fraction = 0.04; // 62k
    cfg.rotation.insert(
        "monetary_policy".into(),
        vec![at_risk::RotationTarget {
            symbol: "FUND_MM".into(),
            fraction: 1.0,
        }],
    );
    let h = harness(cfg);
    let mut s = sig("FUND_LTB", Direction::Bearish, EventState::Confirmed, 1.0);
    s.catalyst = CatalystType::MonetaryPolicy;
    let d = h.engine.evaluate(&s, &pf());
    assert_eq!(d.verdict, Verdict::Modified);
    let q = intent(&d, IntentKind::Rotate, "FUND_MM").quantity;
    assert_eq!(q, 24_554.0); // 62,000 / 2.525
    assert!(check(&d, "limit.event_exposure").detail.contains("CLIPS"));
}

#[test]
fn rotation_never_buys_the_reduced_asset_and_respects_cooldown() {
    let mut cfg = test_config();
    cfg.rotation.insert(
        "geopolitical".into(),
        vec![at_risk::RotationTarget {
            symbol: "THYAO".into(),
            fraction: 1.0,
        }],
    );
    let h = harness(cfg);
    let d = h.engine.evaluate(
        &sig("THYAO", Direction::Bearish, EventState::Confirmed, 1.0),
        &pf(),
    );
    assert_eq!(d.intents.len(), 1);
    assert!(!check(&d, "rotation.THYAO").passed);

    // gold was just sold (opposite to a rotation buy) by a Developing signal: rotation into it is skipped
    let h = default_harness();
    h.engine.evaluate(
        &sig("XAUTRY_G", Direction::Bearish, EventState::Developing, 0.9),
        &pf(),
    );
    let d = h.engine.evaluate(
        &sig("THYAO", Direction::Bearish, EventState::Developing, 1.0),
        &pf(),
    );
    assert!(d.intents.iter().all(|i| i.kind != IntentKind::Rotate));
    assert!(check(&d, "rotation.XAUTRY_G").detail.contains("cooldown"));
    // ... unless Confirmed
    let h = default_harness();
    h.engine.evaluate(
        &sig("XAUTRY_G", Direction::Bearish, EventState::Developing, 0.9),
        &pf(),
    );
    let d = h.engine.evaluate(
        &sig("THYAO", Direction::Bearish, EventState::Confirmed, 1.0),
        &pf(),
    );
    assert!(d.intents.iter().any(|i| i.kind == IntentKind::Rotate));
}

#[test]
fn engine_rejects_rotation_to_unknown_symbol() {
    let mut cfg = test_config();
    cfg.rotation.insert(
        "macro".into(),
        vec![at_risk::RotationTarget {
            symbol: "NOPE".into(),
            fraction: 1.0,
        }],
    );
    let h = default_harness();
    let r = at_risk::RiskEngine::new(
        cfg,
        std::sync::Arc::new(sample_universe()),
        h.md.clone(),
        h.cal.clone(),
        h.clock.clone(),
    );
    assert!(r.unwrap_err().to_string().contains("NOPE"));
}

// ---- 10. closed venue and hedge ------------------------------------------------------------

#[test]
fn closed_venue_schedules_for_next_open() {
    let h = default_harness();
    h.cal.set_closed(Venue::Bist, true);
    let d = h.engine.evaluate(
        &sig("THYAO", Direction::Bearish, EventState::Rumor, 0.8),
        &pf(),
    );
    assert_eq!(d.verdict, Verdict::Approved);
    let i = intent(&d, IntentKind::Reduce, "THYAO");
    assert_eq!(i.not_before, Some(t0() + Duration::hours(12)));
    assert_eq!(
        i.expires_at,
        t0() + Duration::hours(12) + Duration::hours(24)
    );
    assert!(check(&d, "calendar").detail.contains("not_before"));
}

#[test]
fn tefas_after_cutoff_is_scheduled() {
    let h = default_harness();
    later(&h, Duration::hours(2)); // 11:00 UTC, cut-off 10:30
    refresh(&h);
    let mut s = sig("FUND_LTB", Direction::Bearish, EventState::Confirmed, 1.0);
    s.created_at = h.clock.now();
    let d = h.engine.evaluate(&s, &pf());
    assert_eq!(d.verdict, Verdict::Approved, "{:#?}", d.checks);
    let i = intent(&d, IntentKind::Reduce, "FUND_LTB");
    assert!(i.not_before.unwrap() > h.clock.now());
    // before the cut-off it executes immediately
    let h2 = default_harness();
    let d = h2.engine.evaluate(
        &sig("FUND_LTB", Direction::Bearish, EventState::Confirmed, 1.0),
        &pf(),
    );
    assert_eq!(intent(&d, IntentKind::Reduce, "FUND_LTB").not_before, None);
}

/// Calendar that is always closed and reopens a month later.
struct FarCalendar;
impl MarketCalendar for FarCalendar {
    fn is_open(&self, _: Venue, _: Timestamp) -> bool {
        false
    }
    fn next_open(&self, _: Venue, at: Timestamp) -> Timestamp {
        at + Duration::days(30)
    }
    fn order_cutoff(&self, _: Venue, _: Timestamp) -> Option<Timestamp> {
        None
    }
}

#[test]
fn schedule_beyond_horizon_is_rejected() {
    let h = default_harness();
    let e = at_risk::RiskEngine::new(
        test_config(),
        std::sync::Arc::new(sample_universe()),
        h.md.clone(),
        std::sync::Arc::new(FarCalendar),
        h.clock.clone(),
    )
    .unwrap();
    let d = e.evaluate(
        &sig("THYAO", Direction::Bearish, EventState::Confirmed, 1.0),
        &pf(),
    );
    assert_eq!(d.verdict, Verdict::Rejected);
    assert!(!check(&d, "calendar").passed);
}

fn hedge_setup() -> (Harness, PortfolioSnapshot) {
    let mut cfg = test_config();
    cfg.allow_short_hedges = true;
    cfg.max_daily_turnover = 1.0;
    cfg.max_position_weight = 0.5;
    cfg.max_event_fraction = 0.5;
    cfg.max_group_weight.insert("bist".into(), 1.0);
    cfg.state.confirmed.max_increase_weight = 0.08;
    let h = harness(cfg);
    h.cal.set_closed(Venue::Bist, true);
    (
        h,
        pf_with(
            &[
                ("BTCTRY", 0.05),
                ("XAUTRY_G", 20.0),
                ("THYAO", 4000.0),
                ("FUND_LTB", 50_000.0),
            ],
            1_000_000.0,
        ),
    )
}

#[test]
fn closed_venue_bearish_emits_hedge_and_scheduled_unwind() {
    let (h, p) = hedge_setup();
    let d = h.engine.evaluate(
        &sig("THYAO", Direction::Bearish, EventState::Developing, 1.0),
        &p,
    );
    assert_eq!(d.verdict, Verdict::Approved, "{:#?}", d.checks);
    let red = intent(&d, IntentKind::Reduce, "THYAO");
    assert_eq!(red.quantity, 2400.0);
    let hedge = intent(&d, IntentKind::Hedge, "US100");
    // reduction 720k x ratio 1 x beta 0.5 = 360k / 903k per contract = 0.398 -> 0.3 (lot 0.1)
    assert_eq!(hedge.side, Side::Sell);
    assert_eq!(hedge.quantity, 0.3);
    assert_eq!(hedge.not_before, None);
    let unwind = intent(&d, IntentKind::Unwind, "US100");
    assert_eq!(unwind.side, Side::Buy);
    assert_eq!(unwind.quantity, 0.3);
    assert_eq!(unwind.not_before, red.not_before);
    assert!(unwind.not_before.is_some());
}

#[test]
fn hedge_requires_the_flag_state_and_an_open_proxy() {
    let (h, p) = hedge_setup();
    // rumor: no hedge
    let d = h.engine.evaluate(
        &sig("THYAO", Direction::Bearish, EventState::Rumor, 0.9),
        &p,
    );
    assert!(d.intents.iter().all(|i| i.kind != IntentKind::Hedge));
    // proxy venue closed too
    let (h, p) = hedge_setup();
    h.cal.set_closed(Venue::CmeGlobex, true);
    let d = h.engine.evaluate(
        &sig("THYAO", Direction::Bearish, EventState::Developing, 1.0),
        &p,
    );
    assert!(d.intents.iter().all(|i| i.kind != IntentKind::Hedge));
    assert!(!check(&d, "hedge").passed);
    assert_eq!(d.verdict, Verdict::Modified);
    // flag off (default)
    let h = default_harness();
    h.cal.set_closed(Venue::Bist, true);
    let d = h.engine.evaluate(
        &sig("THYAO", Direction::Bearish, EventState::Developing, 1.0),
        &pf(),
    );
    assert!(d.intents.iter().all(|i| i.kind != IntentKind::Hedge));
    assert!(check(&d, "hedge").detail.contains("allow_short_hedges"));
    // open market: no hedge needed
    let (h, p) = hedge_setup();
    h.cal.set_closed(Venue::Bist, false);
    let d = h.engine.evaluate(
        &sig("THYAO", Direction::Bearish, EventState::Developing, 1.0),
        &p,
    );
    assert!(d.intents.iter().all(|i| i.kind != IntentKind::Hedge));
}

#[test]
fn hedge_is_suppressed_in_reduce_only() {
    let (h, p) = hedge_setup();
    h.engine.set_mode(TradingMode::ReduceOnly, "test");
    let d = h.engine.evaluate(
        &sig("THYAO", Direction::Bearish, EventState::Confirmed, 1.0),
        &p,
    );
    assert!(d
        .intents
        .iter()
        .all(|i| matches!(i.kind, IntentKind::Reduce | IntentKind::Unwind)));
    assert!(
        d.intents.iter().all(|i| i.kind != IntentKind::Unwind),
        "no hedge, hence no hedge unwind"
    );
}

// ---- 11. price protection ------------------------------------------------------------------

#[test]
fn limit_prices_and_expiry_follow_urgency() {
    let h = default_harness();
    let mut s = sig("THYAO", Direction::Bearish, EventState::Confirmed, 1.0);
    s.urgency = Urgency::Urgent;
    let d = h.engine.evaluate(&s, &pf());
    let r = intent(&d, IntentKind::Reduce, "THYAO");
    assert_eq!(r.reference_price, 300.0);
    assert!((r.limit_price.unwrap() - 291.0).abs() < 1e-9); // -3%
    assert_eq!(r.expires_at, t0() + Duration::minutes(30));
    assert_eq!(r.urgency, Urgency::Urgent);

    let d = h.engine.evaluate(
        &sig("XAUTRY_G", Direction::Bearish, EventState::Confirmed, 1.0),
        &pf(),
    );
    let r = intent(&d, IntentKind::Reduce, "XAUTRY_G");
    assert!((r.limit_price.unwrap() - 5445.0).abs() < 1e-9); // -1%
    assert_eq!(r.expires_at, t0() + Duration::hours(24));

    let d = h.engine.evaluate(
        &sig("ASELS", Direction::Bullish, EventState::Confirmed, 0.5),
        &pf(),
    );
    let b = intent(&d, IntentKind::Increase, "ASELS");
    assert!((b.limit_price.unwrap() - 151.5).abs() < 1e-9); // +1%
}

#[test]
fn every_decision_explains_itself() {
    let h = default_harness();
    let d = h.engine.evaluate(
        &sig("THYAO", Direction::Bearish, EventState::Developing, 1.0),
        &pf(),
    );
    for name in [
        "mode",
        "inputs",
        "staleness",
        "idempotency",
        "quote",
        "state_policy",
        "sizing",
        "limits",
        "cooldown",
        "rotation",
        "calendar",
        "hedge",
        "price_protection",
    ] {
        assert!(has_check(&d, name), "missing check {name}");
    }
    assert!(d.checks.iter().all(|c| !c.detail.is_empty()));
    assert!(d.signal_id.is_some());
    assert!(d.intents.iter().all(|i| i.decision_id == d.id));
}

// ---- on_event_update (debunk) --------------------------------------------------------------

fn debunk(event_id: Id) -> EventUpdate {
    let mut ev = at_core::testkit::sample_event(EventState::Debunked, t0());
    ev.id = event_id;
    EventUpdate {
        id: new_id(),
        at: t0(),
        event: ev,
        change: EventChange::StateChanged {
            from: EventState::Developing,
        },
        trigger_item: at_core::testkit::raw_item(
            "official",
            SourceKind::Official,
            "denied",
            "denied",
            t0(),
        ),
    }
}

#[test]
fn only_debunked_updates_matter_and_nothing_to_unwind_is_none() {
    let h = default_harness();
    let mut u = debunk(new_id());
    u.event.state = EventState::Confirmed;
    assert!(h.engine.on_event_update(&u, &pf()).is_none());
    assert!(h.engine.on_event_update(&debunk(new_id()), &pf()).is_none());
}

#[test]
fn debunk_unwinds_every_exposure_of_the_event() {
    let h = default_harness();
    let ev = new_id();
    let mut p = pf();
    p.event_exposure = vec![
        EventExposure {
            event_id: ev,
            symbol: "THYAO".into(),
            quantity: 100.0,
        },
        EventExposure {
            event_id: ev,
            symbol: "XAUTRY_G".into(),
            quantity: 8.1,
        },
        EventExposure {
            event_id: new_id(),
            symbol: "BTCTRY".into(),
            quantity: 0.05,
        },
    ];
    let d = h.engine.on_event_update(&debunk(ev), &p).unwrap();
    assert_eq!(d.verdict, Verdict::Approved, "{:#?}", d.checks);
    assert_eq!(d.signal_id, None);
    assert_eq!(d.event_id, Some(ev));
    assert_eq!(d.intents.len(), 2);
    let t = intent(&d, IntentKind::Unwind, "THYAO");
    assert_eq!(
        (t.side, t.quantity, t.urgency),
        (Side::Sell, 100.0, Urgency::Normal)
    );
    assert_eq!(intent(&d, IntentKind::Unwind, "XAUTRY_G").quantity, 8.1);
    assert_eq!(t.event_id, Some(ev));
}

#[test]
fn debunk_unwind_is_capped_at_the_held_quantity_and_reverses_shorts() {
    let h = default_harness();
    let ev = new_id();
    let mut p = pf();
    p.event_exposure = vec![EventExposure {
        event_id: ev,
        symbol: "THYAO".into(),
        quantity: 900.0,
    }];
    p.positions.push(Position {
        symbol: "US100".into(),
        quantity: -0.3,
        avg_price: 21_000.0,
        market_price: 21_000.0,
        market_value: -0.3 * 21_000.0 * 43.0,
    });
    p.event_exposure.push(EventExposure {
        event_id: ev,
        symbol: "US100".into(),
        quantity: -0.3,
    });
    let d = h.engine.on_event_update(&debunk(ev), &p).unwrap();
    assert_eq!(intent(&d, IntentKind::Unwind, "THYAO").quantity, 500.0);
    let hedge_lift = intent(&d, IntentKind::Unwind, "US100");
    assert_eq!((hedge_lift.side, hedge_lift.quantity), (Side::Buy, 0.3));
}

#[test]
fn debunk_respects_mode_and_calendar() {
    let h = default_harness();
    let ev = new_id();
    let mut p = pf();
    p.event_exposure = vec![EventExposure {
        event_id: ev,
        symbol: "THYAO".into(),
        quantity: 100.0,
    }];
    h.engine.set_mode(TradingMode::Halted, "kill");
    let d = h.engine.on_event_update(&debunk(ev), &p).unwrap();
    assert_eq!(d.verdict, Verdict::Rejected);
    assert!(d.intents.is_empty());
    h.engine.set_mode(TradingMode::ReduceOnly, "breaker");
    h.cal.set_closed(Venue::Bist, true);
    let d = h.engine.on_event_update(&debunk(ev), &p).unwrap();
    assert_eq!(d.verdict, Verdict::Approved);
    assert_eq!(
        intent(&d, IntentKind::Unwind, "THYAO").not_before,
        Some(t0() + Duration::hours(12))
    );
}

#[test]
fn debunk_unwind_is_not_repeated_while_pending() {
    let h = default_harness();
    let ev = new_id();
    let mut p = pf();
    p.event_exposure = vec![EventExposure {
        event_id: ev,
        symbol: "THYAO".into(),
        quantity: 100.0,
    }];
    assert_eq!(
        h.engine
            .on_event_update(&debunk(ev), &p)
            .unwrap()
            .intents
            .len(),
        1
    );
    let again = h.engine.on_event_update(&debunk(ev), &p).unwrap();
    assert_eq!(again.verdict, Verdict::Rejected);
    assert!(again.intents.is_empty());
    // after the intent expired it may be re-issued
    later(&h, Duration::hours(25));
    refresh(&h);
    assert_eq!(
        h.engine
            .on_event_update(&debunk(ev), &p)
            .unwrap()
            .intents
            .len(),
        1
    );
}

#[test]
fn debunk_without_price_skips_and_reports() {
    let h = default_harness();
    let ev = new_id();
    let mut p = pf();
    p.event_exposure = vec![
        EventExposure {
            event_id: ev,
            symbol: "THYAO".into(),
            quantity: 100.0,
        },
        EventExposure {
            event_id: ev,
            symbol: "XAUTRY_G".into(),
            quantity: 5.0,
        },
    ];
    h.md.update_quote(Quote {
        symbol: "THYAO".into(),
        bid: None,
        ask: None,
        last: f64::NAN,
        at: t0(),
    });
    let d = h.engine.on_event_update(&debunk(ev), &p).unwrap();
    assert_eq!(d.verdict, Verdict::Modified);
    assert_eq!(d.intents.len(), 1);
    assert!(d.reasons.iter().any(|r| r.contains("THYAO")));
}

// ---- on_snapshot (breakers) ----------------------------------------------------------------

fn snap_at(equity: f64, at: Timestamp) -> PortfolioSnapshot {
    let mut p = pf();
    p.equity = equity;
    p.at = at;
    p
}

#[test]
fn daily_drawdown_trips_reduce_only_once() {
    let h = default_harness();
    assert!(h.engine.on_snapshot(&snap_at(1_000_000.0, t0())).is_empty());
    assert!(h
        .engine
        .on_snapshot(&snap_at(975_000.0, t0() + Duration::minutes(5)))
        .is_empty());
    let alerts = h
        .engine
        .on_snapshot(&snap_at(960_000.0, t0() + Duration::minutes(10)));
    assert_eq!(alerts.len(), 1);
    assert_eq!(alerts[0].severity, Severity::Critical);
    assert_eq!(alerts[0].source, "risk.circuit_breaker");
    assert!(alerts[0].message.contains("daily"));
    assert_eq!(h.engine.mode(), TradingMode::ReduceOnly);
    assert!(h
        .engine
        .on_snapshot(&snap_at(950_000.0, t0() + Duration::minutes(15)))
        .is_empty());
    // the gate really is closed afterwards
    let d = h.engine.evaluate(
        &sig("ASELS", Direction::Bullish, EventState::Confirmed, 1.0),
        &pf(),
    );
    assert_eq!(d.verdict, Verdict::Rejected);
}

#[test]
fn weekly_drawdown_trips_and_can_halt() {
    let mut cfg = test_config();
    cfg.breaker_mode = TradingMode::Halted;
    let h = harness(cfg);
    let mut eq = 1_000_000.0;
    let mut t = t0(); // Wednesday
    h.engine.on_snapshot(&snap_at(eq, t));
    let mut tripped = None;
    for _ in 0..4 {
        t += Duration::days(1);
        eq *= 0.975;
        let a = h.engine.on_snapshot(&snap_at(eq, t));
        if !a.is_empty() {
            tripped = Some(a);
            break;
        }
    }
    let a = tripped.expect("weekly breaker must trip");
    assert!(a[0].message.contains("weekly"));
    assert_eq!(h.engine.mode(), TradingMode::Halted);
}

#[test]
fn breaker_stays_latched_without_auto_resume_and_resumes_with_it() {
    let h = default_harness();
    h.engine.on_snapshot(&snap_at(1_000_000.0, t0()));
    h.engine
        .on_snapshot(&snap_at(900_000.0, t0() + Duration::hours(1)));
    assert_eq!(h.engine.mode(), TradingMode::ReduceOnly);
    h.engine
        .on_snapshot(&snap_at(900_000.0, t0() + Duration::days(1)));
    assert_eq!(
        h.engine.mode(),
        TradingMode::ReduceOnly,
        "auto_resume=false keeps the lock"
    );

    let mut cfg = test_config();
    cfg.auto_resume = true;
    let h = harness(cfg);
    h.engine.on_snapshot(&snap_at(1_000_000.0, t0()));
    h.engine
        .on_snapshot(&snap_at(960_000.0, t0() + Duration::hours(1)));
    assert_eq!(h.engine.mode(), TradingMode::ReduceOnly);
    let a = h
        .engine
        .on_snapshot(&snap_at(960_000.0, t0() + Duration::days(1)));
    assert_eq!(h.engine.mode(), TradingMode::Normal);
    assert_eq!(a[0].severity, Severity::Warning);
}

#[test]
fn auto_resume_never_overrides_the_kill_switch() {
    let mut cfg = test_config();
    cfg.auto_resume = true;
    let h = harness(cfg);
    h.engine.on_snapshot(&snap_at(1_000_000.0, t0()));
    h.engine
        .on_snapshot(&snap_at(960_000.0, t0() + Duration::hours(1)));
    h.engine
        .set_mode(TradingMode::Halted, "operator kill switch");
    h.engine
        .on_snapshot(&snap_at(960_000.0, t0() + Duration::days(2)));
    assert_eq!(h.engine.mode(), TradingMode::Halted);
}

#[test]
fn manual_resume_rebaselines_the_marks() {
    let h = default_harness();
    h.engine.on_snapshot(&snap_at(1_000_000.0, t0()));
    h.engine
        .on_snapshot(&snap_at(960_000.0, t0() + Duration::hours(1)));
    h.engine.set_mode(TradingMode::Normal, "operator resume");
    // 2% below the new baseline: no trip; a further 3% below it trips again
    assert!(h
        .engine
        .on_snapshot(&snap_at(960_000.0, t0() + Duration::hours(2)))
        .is_empty());
    assert!(h
        .engine
        .on_snapshot(&snap_at(940_000.0, t0() + Duration::hours(3)))
        .is_empty());
    assert!(!h
        .engine
        .on_snapshot(&snap_at(930_000.0, t0() + Duration::hours(4)))
        .is_empty());
}

#[test]
fn invalid_equity_fails_closed() {
    let h = default_harness();
    for eq in [f64::NAN, 0.0, -5.0] {
        let h2 = default_harness();
        let a = h2.engine.on_snapshot(&snap_at(eq, t0()));
        assert_eq!(a.len(), 1, "equity {eq}");
        assert_eq!(h2.engine.mode(), TradingMode::ReduceOnly);
    }
    // a healthy engine stays Normal
    assert!(h.engine.on_snapshot(&snap_at(1_550_000.0, t0())).is_empty());
    assert_eq!(h.engine.mode(), TradingMode::Normal);
}

#[test]
fn istanbul_midnight_resets_the_daily_mark() {
    let h = default_harness();
    // 23:30 Istanbul (20:30 UTC) at high equity, 00:30 Istanbul next day 2.5% lower: new day, no trip
    let late = t0() + Duration::hours(11) + Duration::minutes(30); // 20:30 UTC
    h.engine.on_snapshot(&snap_at(1_000_000.0, late));
    assert!(h
        .engine
        .on_snapshot(&snap_at(975_000.0, late + Duration::hours(1)))
        .is_empty());
    assert!(h
        .engine
        .on_snapshot(&snap_at(
            970_000.0,
            late + Duration::hours(1) + Duration::minutes(10)
        ))
        .is_empty());
    assert_eq!(h.engine.mode(), TradingMode::Normal);
}

#[test]
fn config_example_parses_and_matches_defaults_where_documented() {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../config/examples/risk.toml"
    );
    let text = std::fs::read_to_string(path).expect("config/examples/risk.toml");
    let cfg = RiskConfig::from_toml_str(&text).unwrap();
    assert_eq!(cfg.state.rumor.min_confidence, 0.6);
    assert_eq!(cfg.state.confirmed.max_increase_weight, 0.08);
    assert!(cfg.rotation.contains_key("monetary_policy"));
    // and it builds an engine against the sample universe
    let h = default_harness();
    at_risk::RiskEngine::new(
        cfg,
        std::sync::Arc::new(sample_universe()),
        h.md.clone(),
        h.cal.clone(),
        h.clock.clone(),
    )
    .unwrap();
}

// ---- TEFAS has no limit; scheduled reductions use the wide gap band ------------------------

#[test]
fn tefas_intents_have_no_limit_and_explain_why() {
    let h = default_harness();
    let mut s = sig("FUND_LTB", Direction::Bearish, EventState::Confirmed, 1.0);
    s.catalyst = CatalystType::MonetaryPolicy;
    let d = h.engine.evaluate(&s, &pf());
    assert_eq!(intent(&d, IntentKind::Reduce, "FUND_LTB").limit_price, None);
    assert_eq!(intent(&d, IntentKind::Rotate, "FUND_MM").limit_price, None);
    assert!(check(&d, "price_protection")
        .detail
        .contains("TEFAS executes at next NAV"));
    // non-TEFAS intents keep their limit
    let d = h.engine.evaluate(
        &sig("THYAO", Direction::Bearish, EventState::Confirmed, 1.0),
        &pf(),
    );
    assert!(intent(&d, IntentKind::Reduce, "THYAO")
        .limit_price
        .is_some());
}

#[test]
fn scheduled_reduce_uses_wide_band_but_scheduled_rotate_keeps_tight_one() {
    let h = default_harness();
    h.cal.set_closed(Venue::Bist, true);
    let d = h.engine.evaluate(
        &sig("THYAO", Direction::Bearish, EventState::Developing, 1.0),
        &pf(),
    );
    let r = intent(&d, IntentKind::Reduce, "THYAO");
    assert!(r.not_before.is_some());
    assert!((r.limit_price.unwrap() - 270.0).abs() < 1e-9); // -10%
                                                            // rotate into a closed venue: risk-adding, normal band (+1%)
    let h = default_harness();
    h.cal.set_closed(Venue::GoldSpot, true);
    let d = h.engine.evaluate(
        &sig("THYAO", Direction::Bearish, EventState::Developing, 1.0),
        &pf(),
    );
    let rot = intent(&d, IntentKind::Rotate, "XAUTRY_G");
    assert!(rot.not_before.is_some());
    assert!((rot.limit_price.unwrap() - 5555.0).abs() < 1e-9);
    // immediate reduce keeps the tight band
    assert!((intent(&d, IntentKind::Reduce, "THYAO").limit_price.unwrap() - 297.0).abs() < 1e-9);
}

#[test]
fn scheduled_debunk_unwind_uses_wide_band() {
    let h = default_harness();
    h.cal.set_closed(Venue::Bist, true);
    let ev = new_id();
    let mut p = pf();
    p.event_exposure = vec![EventExposure {
        event_id: ev,
        symbol: "THYAO".into(),
        quantity: 100.0,
    }];
    let d = h.engine.on_event_update(&debunk(ev), &p).unwrap();
    assert!((intent(&d, IntentKind::Unwind, "THYAO").limit_price.unwrap() - 270.0).abs() < 1e-9);
}

#[test]
fn weakly_backed_events_trade_smaller() {
    // Same signal, different backing: a story from weak sources trades a fraction of the size.
    let strong = default_harness();
    let mut s = sig("THYAO", Direction::Bearish, EventState::Developing, 1.0);
    s.event_credibility = 0.95;
    let d = strong.engine.evaluate(&s, &pf());
    assert_eq!(intent(&d, IntentKind::Reduce, "THYAO").quantity, 300.0); // 500 x 0.6 x 1.0 x 1.0

    let weak = default_harness();
    let mut s = sig("THYAO", Direction::Bearish, EventState::Developing, 1.0);
    s.event_credibility = 0.6; // factor 0.625
    let d = weak.engine.evaluate(&s, &pf());
    assert_eq!(intent(&d, IntentKind::Reduce, "THYAO").quantity, 187.0); // 300 x 0.625 = 187.5 -> lot 1
    assert!(check(&d, "sizing").detail.contains("backing 0.62"));

    // Buys scale the same way.
    let a = default_harness();
    let mut s = sig("ASELS", Direction::Bullish, EventState::Confirmed, 1.0);
    s.event_credibility = 1.0;
    let full = intent(&a.engine.evaluate(&s, &pf()), IntentKind::Increase, "ASELS").quantity;
    let b = default_harness();
    s.event_credibility = 0.3; // floor: factor 0.25
    let quarter = intent(&b.engine.evaluate(&s, &pf()), IntentKind::Increase, "ASELS").quantity;
    assert!(
        quarter < full * 0.3 && quarter > 0.0,
        "full {full}, weak {quarter}"
    );

    // Disabled: no scaling.
    let mut cfg = test_config();
    cfg.credibility_sizing.enabled = false;
    let off = harness(cfg);
    let mut s = sig("THYAO", Direction::Bearish, EventState::Developing, 1.0);
    s.event_credibility = 0.3;
    assert_eq!(
        intent(&off.engine.evaluate(&s, &pf()), IntentKind::Reduce, "THYAO").quantity,
        300.0
    );
}
