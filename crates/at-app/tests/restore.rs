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

/// A restart with the same news still in the feeds: nothing is handled twice, and a follow-up
/// story joins the story it belongs to (same id) instead of starting a new one.
#[tokio::test]
async fn restart_does_not_reread_news_or_split_stories() {
    use at_core::{RawItem, SourceKind, Verifier};
    std::env::set_current_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/../..")).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = AppConfig::load(std::path::Path::new("config/live-paper.toml")).unwrap();
    cfg.platform.data_dir = dir.path().to_path_buf();
    let journal = dir.path().join("journal.sqlite");
    let now = SystemClock.now();
    let make = |t| {
        let clock: Arc<dyn Clock> = Arc::new(SimClock::new(t));
        build(
            &cfg,
            clock,
            Arc::new(CannedHttp::default()),
            Some(journal.clone()),
        )
        .unwrap()
    };

    // Before the restart: a BBC story was read and journaled, with its dedup key.
    let first = make(now);
    let mut item = RawItem {
        id: at_core::new_id(),
        source_id: "bbc_world".into(),
        source_kind: SourceKind::News,
        received_at: now,
        published_at: Some(now),
        title: "Central bank raises interest rates by two points".into(),
        body: "The central bank raised its policy rate by two percentage points on Thursday."
            .into(),
        url: Some("https://www.bbc.co.uk/news/rates-1".into()),
        author: None,
        lang: Some("en".into()),
        metadata: Default::default(),
    };
    item.metadata.insert(
        at_ingest::DEDUP_KEY.into(),
        "https://www.bbc.co.uk/news/rates-1".into(),
    );
    first
        .pipeline
        .journal()
        .append(&PipelineMessage::RawItem(item.clone()))
        .unwrap();
    let up = first.verifier.process(item.clone()).await.unwrap().unwrap();
    first
        .pipeline
        .journal()
        .append(&PipelineMessage::EventUpdate(up.clone()))
        .unwrap();
    drop(first);

    // After the restart, an hour later.
    let second = make(now + chrono::Duration::hours(1));
    let warm = at_app::warm_start_verifier(&second, cfg.verify.window_hours).unwrap();
    assert_eq!((warm.items, warm.active_events), (1, 1));
    let follow = RawItem {
        id: at_core::new_id(),
        source_id: "aa_en_economy".into(),
        received_at: now + chrono::Duration::hours(1),
        title: "Central bank hikes interest rates by two percentage points".into(),
        url: Some("https://www.aa.com.tr/en/economy/rates".into()),
        metadata: Default::default(),
        ..item
    };
    let up2 = second.verifier.process(follow).await.unwrap().unwrap();
    assert_eq!(up2.event.id, up.event.id, "same story, same id");
    assert_eq!(up2.event.independent_sources, 2);
}
