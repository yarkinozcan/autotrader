//! Regression: TCMB-hike style scenario. Reduce (TEFAS) + Rotate (TEFAS) + a second Reduce that
//! fails, with a NAV drop before the fill, on the real calendar and the paper broker.

mod common;

use at_core::testkit::t0;
use at_core::*;
use chrono::{Duration, TimeZone, Utc};
use common::*;

fn at(d: u32, h: u32, m: u32, s: u32) -> Timestamp {
    Utc.with_ymd_and_hms(2026, 3, d, h, m, s).unwrap()
}

fn leg(
    symbol: &str,
    side: Side,
    qty: f64,
    kind: IntentKind,
    decision: Id,
    now: Timestamp,
) -> OrderIntent {
    let mut i = intent(symbol, side, qty);
    i.kind = kind;
    i.decision_id = decision;
    i.created_at = now;
    i.expires_at = now + Duration::hours(24);
    i
}

#[tokio::test]
async fn reduce_fills_at_nav_then_scaled_rotate_follows_and_nothing_reports_expired() {
    let h = harness_std(test_cfg());
    // Build a FUND_LTB position: bought Wed before the cut-off, filled Thu NAV.
    h.engine
        .submit(intent("FUND_LTB", Side::Buy, 100_000.0))
        .await
        .unwrap();
    h.clock.set(at(12, 6, 0, 0));
    h.refresh();
    assert_eq!(
        h.engine.on_tick().await.unwrap()[0].status,
        ExecStatus::Completed
    );

    // Thursday 15:00 Istanbul: after the cut-off. One decision, three legs.
    let now = at(12, 12, 0, 0);
    h.clock.set(now);
    h.refresh();
    let d = new_id();
    let mut sale = leg("FUND_LTB", Side::Sell, 50_000.0, IntentKind::Reduce, d, now);
    sale.limit_price = Some(1.7712);
    sale.not_before = Some(at(13, 6, 0, 0));
    let mut failing = leg("THYAO", Side::Sell, 100.0, IntentKind::Reduce, d, now); // nothing held: broker rejects
    failing.not_before = Some(at(13, 7, 0, 0));
    let mut rotate = leg("FUND_MM", Side::Buy, 1000.0, IntentKind::Rotate, d, now);
    rotate.not_before = Some(at(13, 6, 0, 30));
    let (sale_id, failing_id, rotate_id) = (sale.id, failing.id, rotate.id);
    for i in [sale, failing, rotate] {
        let r = h.engine.submit(i).await.unwrap();
        assert_eq!(r.status, ExecStatus::Scheduled, "{}", r.detail);
    }

    // Friday: the sale is released (as a NAV order without a limit); the rotate keeps waiting.
    h.clock.set(at(13, 7, 0, 0));
    h.refresh();
    let reports = h.engine.on_tick().await.unwrap();
    let sale_rep = reports.iter().find(|r| r.intent_id == sale_id).unwrap();
    assert_eq!(sale_rep.orders[0].order_type, OrderType::Market);
    assert_eq!(sale_rep.orders[0].limit_price, None);
    assert_eq!(sale_rep.orders[0].status, OrderStatus::Submitted);
    assert!(
        sale_rep.detail.contains("not applicable"),
        "{}",
        sale_rep.detail
    );
    let failing_rep = reports.iter().find(|r| r.intent_id == failing_id).unwrap();
    assert_eq!(failing_rep.status, ExecStatus::Rejected);
    assert!(
        reports.iter().all(|r| r.intent_id != rotate_id),
        "rotate must not be sent yet"
    );
    assert_eq!(h.broker.position_qty("FUND_MM"), 0.0);

    // Saturday: past the original 24 h expiry; the accepted order must not be reported expired.
    h.clock.set(at(14, 13, 0, 0));
    h.refresh();
    for r in h.engine.on_tick().await.unwrap() {
        assert_ne!(r.status, ExecStatus::Expired);
        assert!(!r.detail.contains("expired"), "{}", r.detail);
    }

    // Monday NAV is 2.5% lower: the sale fills at the NAV (no limit), then the rotate is released, scaled.
    h.clock.set(at(16, 6, 0, 0));
    h.refresh();
    h.md.set_price("FUND_LTB", 1.755, h.clock.now());
    let reports = h.engine.on_tick().await.unwrap();
    let sale_rep = reports.iter().find(|r| r.intent_id == sale_id).unwrap();
    assert_eq!(
        sale_rep.status,
        ExecStatus::Completed,
        "{}",
        sale_rep.detail
    );
    assert_eq!(sale_rep.fills[0].price, 1.755);
    let rot_rep = reports.iter().find(|r| r.intent_id == rotate_id).unwrap();
    // Reduce notional: 50k*1.8 filled of 50k*1.8 + 100*300 total => 75%.
    assert_eq!(rot_rep.orders[0].quantity, 750.0, "{}", rot_rep.detail);
    assert_eq!(rot_rep.orders[0].limit_price, None);
    assert!(
        rot_rep.fills.is_empty(),
        "rotate cannot fill before the next NAV"
    );
    assert_ne!(rot_rep.status, ExecStatus::Expired);
    let sale_fill_at = sale_rep.fills[0].at;

    // Tuesday NAV: the rotate fills, strictly after the sale.
    h.clock.set(at(17, 6, 0, 0));
    h.refresh();
    let reports = h.engine.on_tick().await.unwrap();
    let rot_rep = reports.iter().find(|r| r.intent_id == rotate_id).unwrap();
    assert_eq!(rot_rep.status, ExecStatus::Completed, "{}", rot_rep.detail);
    assert_eq!(rot_rep.fills[0].quantity, 750.0);
    assert!(rot_rep.fills[0].at > sale_fill_at);
    assert!(h.engine.reconcile().await.unwrap().ok);
}

#[tokio::test]
async fn rotate_is_rejected_when_the_reduce_does_not_fill() {
    let h = harness_std(test_cfg());
    let d = new_id();
    let mut reduce = leg("THYAO", Side::Sell, 10.0, IntentKind::Reduce, d, t0());
    reduce.kind = IntentKind::Reduce;
    h.broker.fail_next(100);
    let r = h.engine.submit(reduce).await.unwrap();
    assert_eq!(r.status, ExecStatus::Failed);
    let attempts = h.broker.place_attempts();
    let rot = leg("FUND_MM", Side::Buy, 1000.0, IntentKind::Rotate, d, t0());
    let r = h.engine.submit(rot).await.unwrap();
    assert_eq!(r.status, ExecStatus::Rejected);
    assert!(
        r.detail.contains("parent reduction did not fill"),
        "{}",
        r.detail
    );
    assert!(r.orders.is_empty());
    assert_eq!(
        h.broker.place_attempts(),
        attempts,
        "rotate never reached the broker"
    );
}

#[tokio::test]
async fn waiting_rotate_is_rejected_when_a_scheduled_reduce_later_fails() {
    let h = harness_std(test_cfg());
    let d = new_id();
    let mut reduce = leg("THYAO", Side::Sell, 10.0, IntentKind::Reduce, d, t0());
    reduce.not_before = Some(t0() + Duration::hours(1)); // still within the BIST session
    let rot = leg("FUND_MM", Side::Buy, 1000.0, IntentKind::Rotate, d, t0());
    let rot_id = rot.id;
    assert_eq!(
        h.engine.submit(reduce).await.unwrap().status,
        ExecStatus::Scheduled
    );
    assert_eq!(
        h.engine.submit(rot).await.unwrap().status,
        ExecStatus::Scheduled
    );
    h.broker.fail_next(100);
    h.advance(Duration::hours(1) + Duration::seconds(1));
    let reports = h.engine.on_tick().await.unwrap();
    let r = reports.iter().find(|r| r.intent_id == rot_id).unwrap();
    assert_eq!(r.status, ExecStatus::Rejected);
    assert!(
        r.detail.contains("parent reduction did not fill"),
        "{}",
        r.detail
    );
}

#[tokio::test]
async fn rotate_without_a_reduce_in_the_engine_behaves_as_before() {
    let h = harness(test_cfg());
    let rot = leg("THYAO", Side::Buy, 10.0, IntentKind::Rotate, new_id(), t0());
    let r = h.engine.submit(rot).await.unwrap();
    assert_eq!(r.status, ExecStatus::Completed, "{}", r.detail);
}

#[tokio::test]
async fn tefas_orders_never_carry_a_limit() {
    let h = harness_std(test_cfg());
    for urgency in [Urgency::Normal, Urgency::Urgent] {
        let mut i = intent("FUND_MM", Side::Buy, 100.0);
        i.urgency = urgency;
        i.limit_price = Some(2.0);
        let r = h.engine.submit(i).await.unwrap();
        let o = &r.orders[0];
        assert_eq!((o.order_type, o.limit_price), (OrderType::Market, None));
        assert!(r.detail.contains("not applicable"), "{}", r.detail);
    }
}
