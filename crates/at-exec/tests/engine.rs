mod common;

use std::sync::Arc;

use at_core::testkit::t0;
use at_core::*;
use at_exec::ExecConfig;
use chrono::Duration;
use common::*;

fn near(a: f64, b: f64) -> bool {
    (a - b).abs() < 1e-6
}

#[tokio::test]
async fn normal_market_buy_completes_and_ledger_matches_broker() {
    let h = harness(test_cfg());
    let it = intent("THYAO", Side::Buy, 100.0);
    let r = h.engine.submit(it.clone()).await.unwrap();
    assert_eq!(r.status, ExecStatus::Completed, "{}", r.detail);
    assert_eq!(r.fills.len(), 1);
    assert_eq!(r.orders.len(), 1);
    let o = &r.orders[0];
    assert_eq!(o.status, OrderStatus::Filled);
    assert_eq!(o.client_order_id, format!("{}-0", it.id));
    assert_eq!(o.order_type, OrderType::Market);
    assert_eq!(o.avg_fill_price, Some(300.0));
    assert_eq!(r.fills[0].event_id, None);
    let snap = h.engine.snapshot().await;
    assert!(near(snap.cash, 1_000_000.0 - 30_000.0 - 30.0));
    assert_eq!(snap.quantity("THYAO"), 100.0);
    assert!(near(snap.equity, snap.cash + 30_000.0));
    assert_eq!(snap.open_orders, 0);
    let rec = h.engine.reconcile().await.unwrap();
    assert!(rec.ok, "{}", rec.detail);
}

#[tokio::test]
async fn submit_is_idempotent_per_intent_id() {
    let h = harness(test_cfg());
    let it = intent("THYAO", Side::Buy, 10.0);
    let a = h.engine.submit(it.clone()).await.unwrap();
    let b = h.engine.submit(it.clone()).await.unwrap();
    assert_eq!(a.status, ExecStatus::Completed);
    assert_eq!(b.status, ExecStatus::Completed);
    assert!(b.fills.is_empty() && b.orders.is_empty());
    assert_eq!(h.broker.position_qty("THYAO"), 10.0);
    assert_eq!(h.broker.place_attempts(), 1);
}

#[tokio::test]
async fn urgent_is_ioc_and_outside_limit_is_rejected_without_ledger_entry() {
    let h = harness(test_cfg());
    let mut it = intent("THYAO", Side::Buy, 10.0);
    it.urgency = Urgency::Urgent;
    it.limit_price = Some(290.0);
    let r = h.engine.submit(it).await.unwrap();
    assert_eq!(r.status, ExecStatus::Rejected, "{}", r.detail);
    assert_eq!(r.orders[0].order_type, OrderType::Ioc);
    assert_eq!(r.orders[0].status, OrderStatus::Cancelled);
    assert!(r.fills.is_empty());
    let snap = h.engine.snapshot().await;
    assert_eq!(snap.cash, 1_000_000.0);
    assert!(snap.positions.is_empty());

    let mut ok = intent("THYAO", Side::Buy, 10.0);
    ok.urgency = Urgency::Urgent;
    ok.limit_price = Some(303.0);
    let r = h.engine.submit(ok).await.unwrap();
    assert_eq!(r.status, ExecStatus::Completed);
    assert_eq!(r.orders[0].order_type, OrderType::Ioc);
}

#[tokio::test]
async fn normal_with_limit_is_a_limit_order() {
    let h = harness(test_cfg());
    let mut it = intent("THYAO", Side::Buy, 10.0);
    it.limit_price = Some(303.0);
    let r = h.engine.submit(it).await.unwrap();
    assert_eq!(r.orders[0].order_type, OrderType::Limit);
    assert_eq!(r.orders[0].limit_price, Some(303.0));
    assert_eq!(r.status, ExecStatus::Completed);
}

#[tokio::test]
async fn invalid_intents_are_rejected() {
    let h = harness(test_cfg());
    let mut cases = Vec::new();
    for q in [f64::NAN, 0.0, -5.0, f64::INFINITY] {
        cases.push(intent("THYAO", Side::Buy, q));
    }
    let mut bad_ref = intent("THYAO", Side::Buy, 1.0);
    bad_ref.reference_price = f64::NAN;
    cases.push(bad_ref);
    let mut bad_limit = intent("THYAO", Side::Buy, 1.0);
    bad_limit.limit_price = Some(0.0);
    cases.push(bad_limit);
    let mut unknown = intent("THYAO", Side::Buy, 1.0);
    unknown.symbol = "NOPE".into();
    cases.push(unknown);
    for it in cases {
        let r = h.engine.submit(it).await.unwrap();
        assert_eq!(r.status, ExecStatus::Rejected, "{}", r.detail);
        assert!(r.orders.is_empty());
    }
    assert_eq!(h.broker.place_attempts(), 0);
}

#[tokio::test]
async fn expired_intent_is_expired_without_orders() {
    let h = harness(test_cfg());
    let mut it = intent("THYAO", Side::Buy, 1.0);
    it.expires_at = t0();
    let r = h.engine.submit(it).await.unwrap();
    assert_eq!(r.status, ExecStatus::Expired);
    assert!(r.orders.is_empty());
}

#[tokio::test]
async fn routing_picks_first_adapter_serving_the_venue() {
    let a = Arc::new(StubAdapter::new("a", false, 300.0));
    let mut b = StubAdapter::new("b", false, 300.0);
    b.venues = vec![Venue::Bist];
    let b = Arc::new(b);
    let mut only_crypto = StubAdapter::new("crypto_only", false, 4_000_000.0);
    only_crypto.venues = vec![Venue::Crypto];
    let only_crypto = Arc::new(only_crypto);
    // Order matters: crypto_only first serves Crypto; b serves Bist ahead of a.
    let e = stub_engine(
        ExecConfig::default(),
        vec![only_crypto.clone(), b.clone(), a.clone()],
        |_| None,
    )
    .unwrap();
    let r = e.submit(intent("THYAO", Side::Buy, 10.0)).await.unwrap();
    assert_eq!(r.orders[0].broker, "b");
    let r = e.submit(intent("BTCTRY", Side::Buy, 0.01)).await.unwrap();
    assert_eq!(r.orders[0].broker, "crypto_only");
    assert_eq!(a.placed.lock().unwrap().len(), 0);
}

#[tokio::test]
async fn no_adapter_for_venue_is_rejected() {
    let mut only_bist = StubAdapter::new("bist", false, 300.0);
    only_bist.venues = vec![Venue::Bist];
    let e = stub_engine(ExecConfig::default(), vec![Arc::new(only_bist)], |_| None).unwrap();
    let r = e.submit(intent("BTCTRY", Side::Buy, 0.01)).await.unwrap();
    assert_eq!(r.status, ExecStatus::Rejected);
    assert!(r.detail.contains("no broker adapter"), "{}", r.detail);
}

#[tokio::test]
async fn closed_venue_schedules_then_releases_at_open() {
    let h = harness(test_cfg());
    let fixed = h.fixed.as_ref().unwrap();
    fixed.set_closed(Venue::Bist, true);
    let it = intent("THYAO", Side::Buy, 10.0);
    let r = h.engine.submit(it).await.unwrap();
    assert_eq!(r.status, ExecStatus::Scheduled);
    assert!(r.orders.is_empty());
    assert_eq!(h.engine.snapshot().await.open_orders, 1);
    assert!(h.engine.on_tick().await.unwrap().is_empty());

    // Time passes but the venue is still closed: nothing happens.
    h.advance(Duration::hours(13));
    assert!(h.engine.on_tick().await.unwrap().is_empty());
    assert_eq!(h.broker.position_qty("THYAO"), 0.0);

    fixed.set_closed(Venue::Bist, false);
    h.advance(Duration::hours(1));
    let reports = h.engine.on_tick().await.unwrap();
    assert_eq!(reports.len(), 1);
    assert_eq!(
        reports[0].status,
        ExecStatus::Completed,
        "{}",
        reports[0].detail
    );
    assert_eq!(h.broker.position_qty("THYAO"), 10.0);
    assert!(h.engine.on_tick().await.unwrap().is_empty());
}

#[tokio::test]
async fn not_before_in_the_future_schedules() {
    let h = harness(test_cfg());
    let mut it = intent("BTCTRY", Side::Buy, 0.01);
    it.not_before = Some(t0() + Duration::minutes(30));
    let r = h.engine.submit(it).await.unwrap();
    assert_eq!(r.status, ExecStatus::Scheduled);
    h.advance(Duration::minutes(29));
    assert!(h.engine.on_tick().await.unwrap().is_empty());
    h.advance(Duration::minutes(2));
    let reports = h.engine.on_tick().await.unwrap();
    assert_eq!(reports[0].status, ExecStatus::Completed);
}

#[tokio::test]
async fn scheduled_intent_expires_if_never_released() {
    let h = harness(test_cfg());
    h.fixed.as_ref().unwrap().set_closed(Venue::Bist, true);
    let mut it = intent("THYAO", Side::Buy, 10.0);
    it.expires_at = t0() + Duration::hours(20);
    let r = h.engine.submit(it).await.unwrap();
    assert_eq!(r.status, ExecStatus::Scheduled);
    h.advance(Duration::hours(21));
    let reports = h.engine.on_tick().await.unwrap();
    assert_eq!(reports[0].status, ExecStatus::Expired);
    assert_eq!(h.engine.snapshot().await.open_orders, 0);
}

#[tokio::test]
async fn intent_that_cannot_run_before_expiry_is_expired_immediately() {
    let h = harness(test_cfg());
    h.fixed.as_ref().unwrap().set_closed(Venue::Bist, true); // reopens in 12h
    let mut it = intent("THYAO", Side::Buy, 10.0);
    it.expires_at = t0() + Duration::hours(2);
    let r = h.engine.submit(it).await.unwrap();
    assert_eq!(r.status, ExecStatus::Expired);
}

#[tokio::test]
async fn twap_releases_one_slice_per_interval() {
    let h = harness(test_cfg());
    let it = intent("THYAO", Side::Buy, 1000.0); // 300k > 250k threshold
    let r = h.engine.submit(it.clone()).await.unwrap();
    assert_eq!(r.status, ExecStatus::Partial, "{}", r.detail);
    assert_eq!(r.orders.len(), 2, "parent + first child");
    let parent = r
        .orders
        .iter()
        .find(|o| o.parent_order_id.is_none())
        .unwrap();
    let child = r
        .orders
        .iter()
        .find(|o| o.parent_order_id.is_some())
        .unwrap();
    assert_eq!(parent.quantity, 1000.0);
    assert_eq!(child.quantity, 200.0);
    assert_eq!(child.parent_order_id, Some(parent.id));
    assert_eq!(parent.status, OrderStatus::PartiallyFilled);
    assert_eq!(r.fills.len(), 1);
    assert_eq!(h.engine.snapshot().await.open_orders, 0);

    // Too early: nothing.
    h.advance(Duration::seconds(299));
    assert!(h.engine.on_tick().await.unwrap().is_empty());

    let mut total_fills = 1;
    let mut last = None;
    for i in 1..5 {
        h.advance(Duration::seconds(if i == 1 { 1 } else { 300 }));
        let reports = h.engine.on_tick().await.unwrap();
        assert_eq!(reports.len(), 1, "slice {i}");
        total_fills += reports[0].fills.len();
        last = Some(reports[0].clone());
        assert_eq!(h.broker.position_qty("THYAO"), 200.0 * (i + 1) as f64);
    }
    let last = last.unwrap();
    assert_eq!(last.status, ExecStatus::Completed, "{}", last.detail);
    assert_eq!(total_fills, 5);
    let orders = h.engine.orders_for_intent(it.id).await;
    assert_eq!(orders.len(), 6);
    assert_eq!(orders[0].status, OrderStatus::Filled);
    assert_eq!(orders[0].filled_qty, 1000.0);
    assert_eq!(orders[0].client_order_id, format!("{}-parent", it.id));
    for (n, c) in orders[1..].iter().enumerate() {
        assert_eq!(c.client_order_id, format!("{}-{}", it.id, n));
        assert_eq!(c.status, OrderStatus::Filled);
    }
    assert!(h.engine.on_tick().await.unwrap().is_empty());
    assert!(h.engine.reconcile().await.unwrap().ok);
}

#[tokio::test]
async fn urgent_orders_never_twap() {
    let h = harness(test_cfg());
    let mut it = intent("THYAO", Side::Buy, 1000.0);
    it.urgency = Urgency::Urgent;
    it.limit_price = Some(310.0);
    let r = h.engine.submit(it).await.unwrap();
    assert_eq!(r.status, ExecStatus::Completed);
    assert_eq!(r.orders.len(), 1);
}

#[tokio::test]
async fn twap_stops_remaining_slices_when_one_is_rejected() {
    // Cash for exactly two slices of 200 x 300 = 60k (+fees).
    let mut cfg = test_cfg();
    cfg.starting_cash = 125_000.0;
    cfg.paper.starting_cash = 125_000.0;
    cfg.twap_threshold = 100_000.0;
    let h = harness(cfg);
    let it = intent("THYAO", Side::Buy, 1000.0);
    let r = h.engine.submit(it.clone()).await.unwrap();
    assert_eq!(r.status, ExecStatus::Partial);
    h.advance(Duration::seconds(300));
    h.engine.on_tick().await.unwrap();
    h.advance(Duration::seconds(300));
    let reports = h.engine.on_tick().await.unwrap();
    assert_eq!(
        reports[0].status,
        ExecStatus::Partial,
        "{}",
        reports[0].detail
    );
    assert!(
        reports[0].detail.contains("insufficient cash"),
        "{}",
        reports[0].detail
    );
    assert_eq!(h.broker.position_qty("THYAO"), 400.0);
    let orders = h.engine.orders_for_intent(it.id).await;
    assert_eq!(
        orders[0].status,
        OrderStatus::Cancelled,
        "parent with partial fill is cancelled"
    );
    assert_eq!(orders.len(), 4);
    h.advance(Duration::seconds(600));
    assert!(
        h.engine.on_tick().await.unwrap().is_empty(),
        "no further slices after the rejection"
    );
}

#[tokio::test]
async fn tefas_order_fills_at_next_nav_via_tick() {
    let h = harness_std(test_cfg()); // t0 = Wed 12:00 Istanbul, before the 13:30 cut-off
    let it = intent("FUND_MM", Side::Buy, 10_000.0);
    let r = h.engine.submit(it).await.unwrap();
    assert_eq!(r.status, ExecStatus::Scheduled, "{}", r.detail);
    assert_eq!(r.orders[0].status, OrderStatus::Submitted);
    assert_eq!(r.orders[0].order_type, OrderType::Market);
    assert!(r.fills.is_empty());
    assert_eq!(h.engine.snapshot().await.open_orders, 1);
    h.advance(Duration::hours(2));
    assert!(h.engine.on_tick().await.unwrap().is_empty());
    // Thursday 09:00 Istanbul = 06:00 UTC.
    h.clock.set(t0() - Duration::hours(3) + Duration::days(1));
    h.md.set_price("FUND_MM", 2.6, h.clock.now());
    let reports = h.engine.on_tick().await.unwrap();
    assert_eq!(reports.len(), 1);
    assert_eq!(
        reports[0].status,
        ExecStatus::Completed,
        "{}",
        reports[0].detail
    );
    assert_eq!(reports[0].fills[0].price, 2.6);
    assert_eq!(h.engine.snapshot().await.quantity("FUND_MM"), 10_000.0);
    assert!(h.engine.reconcile().await.unwrap().ok);
}

#[tokio::test]
async fn tefas_after_cutoff_is_scheduled_to_next_business_day() {
    let h = harness_std(test_cfg());
    h.advance(Duration::hours(3)); // 15:00 Istanbul, after cut-off
    let r = h
        .engine
        .submit(intent("FUND_MM", Side::Buy, 1000.0))
        .await
        .unwrap();
    assert_eq!(r.status, ExecStatus::Scheduled);
    assert!(
        r.orders.is_empty(),
        "held by the engine, not yet sent to the broker"
    );
    assert_eq!(h.broker.place_attempts(), 0);
    // Thursday 09:00 Istanbul: released and placed; fills one business day later.
    h.clock.set(t0() - Duration::hours(3) + Duration::days(1));
    h.refresh();
    let reports = h.engine.on_tick().await.unwrap();
    assert_eq!(reports[0].orders[0].status, OrderStatus::Submitted);
    h.clock.set(t0() - Duration::hours(3) + Duration::days(2));
    h.refresh();
    let reports = h.engine.on_tick().await.unwrap();
    assert_eq!(reports[0].status, ExecStatus::Completed);
}

#[tokio::test]
async fn retries_then_succeeds() {
    let h = harness(test_cfg());
    h.broker.fail_next(2);
    let r = h
        .engine
        .submit(intent("THYAO", Side::Buy, 10.0))
        .await
        .unwrap();
    assert_eq!(r.status, ExecStatus::Completed, "{}", r.detail);
    assert_eq!(h.broker.place_attempts(), 3);
    assert_eq!(h.broker.position_qty("THYAO"), 10.0);
}

#[tokio::test]
async fn retries_exhausted_marks_failed() {
    let h = harness(test_cfg());
    h.broker.fail_next(100);
    let r = h
        .engine
        .submit(intent("THYAO", Side::Buy, 10.0))
        .await
        .unwrap();
    assert_eq!(r.status, ExecStatus::Failed);
    assert_eq!(h.broker.place_attempts(), 4, "1 attempt + max_retries(3)");
    assert_eq!(r.orders[0].status, OrderStatus::Rejected);
    assert!(
        r.detail.contains("broker error after 4 attempts"),
        "{}",
        r.detail
    );
    assert!(r.fills.is_empty());
    assert_eq!(h.engine.snapshot().await.cash, 1_000_000.0);
}

#[tokio::test]
async fn ledger_average_price_and_realized_pnl_through_the_engine() {
    let h = harness(test_cfg());
    h.engine
        .submit(intent("THYAO", Side::Buy, 100.0))
        .await
        .unwrap();
    h.md.set_price("THYAO", 330.0, t0());
    h.engine
        .submit(intent("THYAO", Side::Buy, 100.0))
        .await
        .unwrap();
    let snap = h.engine.snapshot().await;
    let p = snap.position("THYAO").unwrap();
    assert_eq!(p.quantity, 200.0);
    assert!(near(p.avg_price, 315.0));
    assert_eq!(p.market_price, 330.0);
    assert!(near(p.market_value, 66_000.0));

    h.md.set_price("THYAO", 340.0, t0());
    let mut sell = intent("THYAO", Side::Sell, 50.0);
    sell.kind = IntentKind::Reduce;
    let r = h.engine.submit(sell).await.unwrap();
    assert_eq!(r.status, ExecStatus::Completed);
    assert!(near(h.engine.realized_pnl().await, 50.0 * (340.0 - 315.0)));
    assert!(near(
        h.engine.fees_paid().await,
        (30_000.0 + 33_000.0 + 17_000.0) * 0.001
    ));
    assert!(h.engine.reconcile().await.unwrap().ok);
}

#[tokio::test]
async fn event_exposure_follows_fills_and_unwinds() {
    let h = harness(test_cfg());
    let ev = new_id();
    let mut buy = intent("THYAO", Side::Buy, 100.0);
    buy.event_id = Some(ev);
    let r = h.engine.submit(buy).await.unwrap();
    assert_eq!(r.fills[0].event_id, Some(ev));
    let snap = h.engine.snapshot().await;
    assert_eq!(snap.event_exposure.len(), 1);
    assert_eq!(snap.event_exposure[0].event_id, ev);
    assert_eq!(snap.event_exposure[0].quantity, 100.0);
    let mut unwind = intent("THYAO", Side::Sell, 100.0);
    unwind.kind = IntentKind::Unwind;
    unwind.event_id = Some(ev);
    h.engine.submit(unwind).await.unwrap();
    assert!(h.engine.snapshot().await.event_exposure.is_empty());
}

#[tokio::test]
async fn foreign_currency_asset_is_converted_to_base() {
    let h = harness(test_cfg());
    let r = h
        .engine
        .submit(intent("US100", Side::Buy, 0.1))
        .await
        .unwrap();
    assert_eq!(r.status, ExecStatus::Completed, "{}", r.detail);
    let snap = h.engine.snapshot().await;
    assert!(near(
        snap.position("US100").unwrap().market_value,
        2_100.0 * 43.0
    ));
    assert!(near(snap.cash, 1_000_000.0 - 2_100.0 * 43.0 * 1.0002));
    assert!(h.engine.reconcile().await.unwrap().ok);
}

#[tokio::test]
async fn missing_fx_rate_rejects_instead_of_guessing() {
    let h = harness(test_cfg());
    h.md.update_quote(Quote {
        symbol: "USDTRY".into(),
        bid: None,
        ask: None,
        last: f64::NAN,
        at: t0(),
    });
    let r = h
        .engine
        .submit(intent("US100", Side::Buy, 1.0))
        .await
        .unwrap();
    assert_eq!(r.status, ExecStatus::Rejected);
    assert!(r.detail.contains("FX"), "{}", r.detail);
    assert_eq!(h.broker.place_attempts(), 0);
}

#[tokio::test]
async fn resting_limit_fills_on_tick_when_price_improves() {
    let h = harness(test_cfg());
    let mut it = intent("THYAO", Side::Buy, 10.0);
    it.limit_price = Some(299.0);
    let r = h.engine.submit(it).await.unwrap();
    assert_eq!(r.status, ExecStatus::Scheduled);
    assert_eq!(r.orders[0].status, OrderStatus::Submitted);
    assert_eq!(h.engine.snapshot().await.open_orders, 1);
    h.md.set_price("THYAO", 295.0, t0());
    let reports = h.engine.on_tick().await.unwrap();
    assert_eq!(reports[0].status, ExecStatus::Completed);
    assert_eq!(reports[0].fills[0].price, 295.0);
}

#[tokio::test]
async fn resting_limit_expires_and_is_cancelled_at_the_broker() {
    let h = harness(test_cfg());
    let mut it = intent("THYAO", Side::Buy, 10.0);
    it.limit_price = Some(299.0);
    it.expires_at = t0() + Duration::hours(1);
    let r = h.engine.submit(it.clone()).await.unwrap();
    let cid = r.orders[0].client_order_id.clone();
    h.advance(Duration::hours(2));
    let reports = h.engine.on_tick().await.unwrap();
    assert_eq!(
        reports[0].status,
        ExecStatus::Expired,
        "{}",
        reports[0].detail
    );
    assert_eq!(reports[0].orders[0].status, OrderStatus::Expired);
    assert_eq!(
        h.broker.poll_order(&cid).await.unwrap().status,
        OrderStatus::Cancelled
    );
    assert_eq!(h.engine.snapshot().await.open_orders, 0);
    assert!(h.engine.on_tick().await.unwrap().is_empty());
}

#[tokio::test]
async fn reconcile_detects_position_and_cash_mismatch() {
    let h = harness(test_cfg());
    h.engine
        .submit(intent("THYAO", Side::Buy, 10.0))
        .await
        .unwrap();
    assert!(h.engine.reconcile().await.unwrap().ok);

    h.broker.force_position("THYAO", 11.0);
    let r = h.engine.reconcile().await.unwrap();
    assert!(!r.ok);
    assert_eq!(r.mismatches.len(), 1);
    assert_eq!(r.mismatches[0].symbol, "THYAO");
    assert_eq!(r.mismatches[0].ledger_qty, 10.0);
    assert_eq!(r.mismatches[0].broker_qty, 11.0);

    h.broker.force_position("THYAO", 10.0);
    h.broker.force_position("ASELS", 3.0);
    let r = h.engine.reconcile().await.unwrap();
    assert!(!r.ok);
    assert_eq!(r.mismatches[0].symbol, "ASELS");

    h.broker.force_position("ASELS", 0.0);
    assert!(h.engine.reconcile().await.unwrap().ok);
    h.broker.force_cash(h.broker.cash_now() + 100.0);
    let r = h.engine.reconcile().await.unwrap();
    assert!(!r.ok);
    assert!(r.mismatches.is_empty());
    assert!(r.detail.contains("cash mismatch"), "{}", r.detail);
}

#[tokio::test]
async fn mismatched_starting_cash_shows_up_in_reconcile() {
    let mut cfg = test_cfg();
    cfg.paper.starting_cash = 500_000.0;
    let h = harness(cfg);
    assert!(!h.engine.reconcile().await.unwrap().ok);
}

#[tokio::test]
async fn invalid_broker_fill_price_is_a_rejection_not_a_ledger_entry() {
    for bad in [f64::NAN, f64::INFINITY, 0.0, -1.0] {
        let stub = Arc::new(StubAdapter::new("stub", false, bad));
        let e = stub_engine(ExecConfig::default(), vec![stub], |_| None).unwrap();
        let r = e.submit(intent("THYAO", Side::Buy, 10.0)).await.unwrap();
        assert_eq!(r.status, ExecStatus::Rejected, "price {bad}: {}", r.detail);
        assert!(r.fills.is_empty());
        assert_eq!(r.orders[0].status, OrderStatus::Rejected);
        let snap = e.snapshot().await;
        assert_eq!(snap.cash, 1_000_000.0);
        assert!(snap.positions.is_empty());
    }
}

#[tokio::test]
async fn overfilled_broker_ack_is_rejected() {
    struct Over;
    #[async_trait::async_trait]
    impl BrokerAdapter for Over {
        fn name(&self) -> &str {
            "over"
        }
        fn venues(&self) -> Vec<Venue> {
            vec![Venue::Bist]
        }
        fn is_live(&self) -> bool {
            false
        }
        async fn place(&self, o: &Order) -> anyhow::Result<BrokerAck> {
            Ok(BrokerAck {
                broker_order_id: "x".into(),
                status: OrderStatus::Filled,
                fills: vec![BrokerFill {
                    quantity: o.quantity * 2.0,
                    price: 300.0,
                    fee: 0.0,
                    at: t0(),
                }],
                reject_reason: None,
            })
        }
        async fn cancel(&self, _: &str) -> anyhow::Result<()> {
            Ok(())
        }
        async fn poll_order(&self, _: &str) -> anyhow::Result<BrokerAck> {
            anyhow::bail!("none")
        }
        async fn positions(&self) -> anyhow::Result<Vec<BrokerPosition>> {
            Ok(vec![])
        }
        async fn cash(&self) -> anyhow::Result<f64> {
            Ok(1_000_000.0)
        }
    }
    let e = stub_engine(ExecConfig::default(), vec![Arc::new(Over)], |_| None).unwrap();
    let r = e.submit(intent("THYAO", Side::Buy, 10.0)).await.unwrap();
    assert_eq!(r.status, ExecStatus::Rejected);
    assert!(e.snapshot().await.positions.is_empty());
}

#[tokio::test]
async fn broker_rejection_is_reported_with_reason() {
    let h = harness(test_cfg());
    let r = h
        .engine
        .submit(intent("THYAO", Side::Sell, 10.0))
        .await
        .unwrap(); // nothing held
    assert_eq!(r.status, ExecStatus::Rejected);
    assert!(r.detail.contains("insufficient position"), "{}", r.detail);
    assert_eq!(r.orders[0].status, OrderStatus::Rejected);
    assert_eq!(
        r.orders[0].reject_reason.as_deref(),
        Some("insufficient position")
    );
}

#[tokio::test]
async fn snapshot_is_deterministic_and_sorted() {
    let h = harness(test_cfg());
    h.engine
        .submit(intent("THYAO", Side::Buy, 10.0))
        .await
        .unwrap();
    h.engine
        .submit(intent("ASELS", Side::Buy, 10.0))
        .await
        .unwrap();
    h.engine
        .submit(intent("BTCTRY", Side::Buy, 0.01))
        .await
        .unwrap();
    let a = h.engine.snapshot().await;
    let b = h.engine.snapshot().await;
    assert_eq!(a, b);
    let syms: Vec<&str> = a.positions.iter().map(|p| p.symbol.as_str()).collect();
    assert_eq!(syms, vec!["ASELS", "BTCTRY", "THYAO"]);
}
