//! Trades approved but still waiting (e.g. gold over the weekend) survive a restart.

use std::sync::Arc;

use at_app::{
    build, load_pending, pending_path, restore_portfolio, save_pending, AppConfig, System,
};
use at_core::http::CannedHttp;
use at_core::{
    new_id, Clock, Executor, Fill, IntentKind, OrderIntent, PendingStage, PipelineMessage, Side,
    SimClock, Urgency,
};
use chrono::{DateTime, Duration, TimeZone, Utc};

/// Saturday 19 Dec 2026, 20:04 UTC: spot gold is closed until Sunday 22:00 UTC.
fn saturday() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 19, 20, 4, 0).unwrap()
}

struct Env {
    _dir: tempfile::TempDir,
    cfg: AppConfig,
    journal: std::path::PathBuf,
}

fn env() -> Env {
    std::env::set_current_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/../..")).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = AppConfig::load(std::path::Path::new("config/live-paper.toml")).unwrap();
    cfg.platform.data_dir = dir.path().to_path_buf();
    let journal = dir.path().join("journal.sqlite");
    Env {
        _dir: dir,
        cfg,
        journal,
    }
}

fn start(e: &Env, now: DateTime<Utc>) -> System {
    let clock: Arc<dyn Clock> = Arc::new(SimClock::new(now));
    build(
        &e.cfg,
        clock,
        Arc::new(CannedHttp::default()),
        Some(e.journal.clone()),
    )
    .unwrap()
}

fn gold_buy(now: DateTime<Utc>) -> OrderIntent {
    OrderIntent {
        id: new_id(),
        decision_id: new_id(),
        signal_id: None,
        event_id: None,
        created_at: now,
        symbol: "XAUTRY_G".into(),
        side: Side::Buy,
        quantity: 3.15,
        kind: IntentKind::Increase,
        urgency: Urgency::Normal,
        reference_price: 5981.66,
        limit_price: Some(6041.48),
        not_before: Some(Utc.with_ymd_and_hms(2026, 12, 20, 22, 0, 0).unwrap()),
        expires_at: Utc.with_ymd_and_hms(2026, 12, 21, 22, 0, 0).unwrap(),
    }
}

/// First run: the gold buy is scheduled and saved; the run stops.
async fn first_run(e: &Env) -> OrderIntent {
    let sys = start(e, saturday());
    restore_portfolio(&sys).await.unwrap();
    let intent = gold_buy(saturday());
    sys.executor.submit(intent.clone()).await.unwrap();
    let p = sys.executor.pending().await;
    assert_eq!(p.len(), 1);
    assert_eq!(p[0].stage, PendingStage::Scheduled);
    assert_eq!(
        save_pending(&sys.executor, &pending_path(&e.cfg))
            .await
            .unwrap(),
        1
    );
    intent
}

#[tokio::test]
async fn scheduled_gold_buy_survives_a_restart() {
    let e = env();
    let intent = first_run(&e).await;
    let sys = start(&e, saturday() + Duration::hours(2));
    let p = load_pending(&sys, &pending_path(&e.cfg)).unwrap();
    assert_eq!(sys.pipeline.carry_over(p).await, (1, 0));
    let now = sys.executor.pending().await;
    assert_eq!(now.len(), 1);
    assert_eq!(now[0].intent.id, intent.id);
    assert_eq!(now[0].intent.quantity, 3.15);
    assert_eq!(now[0].stage, PendingStage::Scheduled);
    assert_eq!(
        now[0].release_at, intent.not_before,
        "still waits for the gold market to open"
    );
}

#[tokio::test]
async fn a_fill_after_the_last_save_is_not_bought_twice() {
    let e = env();
    let intent = first_run(&e).await;
    // Power cut after 2 of 3.15 grams were bought but before the next save.
    let sys = start(&e, saturday() + Duration::hours(2));
    sys.pipeline
        .journal()
        .append(&PipelineMessage::Fill(Fill {
            id: new_id(),
            order_id: new_id(),
            intent_id: intent.id,
            event_id: None,
            symbol: "XAUTRY_G".into(),
            side: Side::Buy,
            quantity: 2.0,
            price: 6000.0,
            fee: 0.0,
            at: saturday(),
            broker: "paper".into(),
        }))
        .unwrap();
    let p = load_pending(&sys, &pending_path(&e.cfg)).unwrap();
    assert_eq!(p.len(), 1);
    assert!(
        (p[0].intent.quantity - 1.15).abs() < 1e-9,
        "{}",
        p[0].intent.quantity
    );
}

#[tokio::test]
async fn expired_and_stopped_trades_are_not_resubmitted() {
    let e = env();
    first_run(&e).await;
    // Engine off until after the expiry.
    let sys = start(&e, Utc.with_ymd_and_hms(2026, 12, 22, 9, 0, 0).unwrap());
    let p = load_pending(&sys, &pending_path(&e.cfg)).unwrap();
    assert_eq!(sys.pipeline.carry_over(p).await, (0, 1));
    assert!(sys.executor.pending().await.is_empty());

    // Trading stopped (kill switch): nothing is resubmitted.
    let e = env();
    first_run(&e).await;
    std::fs::write(e.cfg.platform.data_dir.join("KILL"), "stopped").unwrap();
    let sys = start(&e, saturday() + Duration::hours(1));
    sys.pipeline.refresh_kill_switch().await;
    let p = load_pending(&sys, &pending_path(&e.cfg)).unwrap();
    assert_eq!(sys.pipeline.carry_over(p).await, (0, 1));
    assert!(sys.executor.pending().await.is_empty());
}
