//! A restarted engine continues from the last saved portfolio instead of starting over in cash.

use std::sync::Arc;

use at_app::{build, restore_portfolio, AppConfig};
use at_core::http::CannedHttp;
use at_core::{
    Clock, EventExposure, Executor, PipelineMessage, PortfolioSnapshot, Position, SimClock,
    SystemClock,
};

#[tokio::test]
async fn restart_continues_from_the_saved_portfolio() {
    std::env::set_current_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/../..")).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = AppConfig::load(std::path::Path::new("config/live-paper.toml")).unwrap();
    cfg.platform.data_dir = dir.path().to_path_buf();
    let journal = dir.path().join("journal.sqlite");
    let now = SystemClock.now();
    let make = || {
        let clock: Arc<dyn Clock> = Arc::new(SimClock::new(now));
        build(
            &cfg,
            clock,
            Arc::new(CannedHttp::default()),
            Some(journal.clone()),
        )
        .unwrap()
    };

    // First run: nothing saved, so nothing is restored.
    let first = make();
    assert!(restore_portfolio(&first).await.unwrap().is_none());
    let event = at_core::new_id();
    let saved = PortfolioSnapshot {
        at: now,
        base_currency: "TRY".into(),
        cash: 700_000.0,
        positions: vec![Position {
            symbol: "BTCTRY".into(),
            quantity: 0.1,
            avg_price: 2_900_000.0,
            market_price: 3_100_000.0,
            market_value: 310_000.0,
        }],
        equity: 1_010_000.0,
        event_exposure: vec![EventExposure {
            event_id: event,
            symbol: "BTCTRY".into(),
            quantity: 0.1,
        }],
        open_orders: 0,
    };
    first
        .pipeline
        .journal()
        .append(&PipelineMessage::Snapshot(saved.clone()))
        .unwrap();
    drop(first);

    // Second run picks it up everywhere: ledger, broker and risk.
    let second = make();
    let restored = restore_portfolio(&second).await.unwrap().expect("restored");
    assert_eq!(restored.equity, 1_010_000.0);
    assert_eq!(second.paper_broker.cash_now(), 700_000.0);
    assert_eq!(second.paper_broker.position_qty("BTCTRY"), 0.1);
    // No BTC quote yet: the holding keeps its saved mark instead of dropping to zero or cost.
    let snap = second.executor.snapshot().await;
    assert_eq!(snap.cash, 700_000.0);
    let btc = snap.position("BTCTRY").unwrap();
    assert_eq!(
        (btc.quantity, btc.avg_price, btc.market_value),
        (0.1, 2_900_000.0, 310_000.0)
    );
    assert_eq!(snap.event_exposure.len(), 1);
    assert!((snap.equity - 1_010_000.0).abs() < 1e-6);
    // Ledger and broker agree, so reconciliation is clean.
    let rec = second.executor.reconcile().await.unwrap();
    assert!(rec.ok, "{rec:?}");
}
