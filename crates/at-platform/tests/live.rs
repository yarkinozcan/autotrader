mod common;

use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use at_core::*;
use common::*;
use tokio::sync::watch;

/// Start the live loop on `h` and return (shutdown sender, join handle).
fn start(
    h: &Harness,
) -> (
    watch::Sender<bool>,
    tokio::task::JoinHandle<anyhow::Result<()>>,
) {
    let (tx, rx) = watch::channel(false);
    let p = h.pipeline.clone();
    (tx, tokio::spawn(p.run(rx)))
}

async fn stop(tx: watch::Sender<bool>, handle: tokio::task::JoinHandle<anyhow::Result<()>>) {
    tx.send(true).unwrap();
    tokio::time::timeout(Duration::from_secs(30), handle)
        .await
        .expect("shutdown timed out")
        .unwrap()
        .unwrap();
}

#[tokio::test(start_paused = true)]
async fn live_loop_processes_items_and_housekeeps() {
    let h = harness_with(|c| c.tick_interval_secs = 1, vec![]);
    h.item("rate hike");
    let (tx, handle) = start(&h);
    tokio::time::sleep(Duration::from_secs(3)).await;
    stop(tx, handle).await;

    let kinds = h.kinds();
    for k in [
        "raw_item",
        "event_update",
        "signal",
        "risk_decision",
        "order",
        "fill",
        "snapshot",
    ] {
        assert!(kinds.iter().any(|x| x == k), "missing {k} in {kinds:?}");
    }
    assert!(h.exec.on_tick_calls.load(Ordering::SeqCst) >= 3);
    let msgs: Vec<String> = h.alerts().into_iter().map(|a| a.message).collect();
    assert!(
        msgs.iter()
            .any(|m| m.starts_with("pipeline started: 1 source(s), 0 feed(s)")),
        "{msgs:?}"
    );
    assert!(msgs.iter().any(|m| m == "pipeline stopped"));
    h.journal.verify_chain().unwrap();
}

#[tokio::test(start_paused = true)]
async fn failing_and_panicking_sources_are_restarted_with_backoff_and_alert() {
    let h = harness_with(
        |c| {
            c.alert_after_failures = 2;
            c.backoff_initial_secs = 1;
        },
        vec![],
    );
    h.source.fail_polls.store(3, Ordering::SeqCst);
    h.source.panic_polls.store(1, Ordering::SeqCst); // panics first, then three errors
    h.item("arrives after recovery");
    let (tx, handle) = start(&h);
    // Failures at t=0,1,3,7 virtual seconds (1,2,4 s backoff); success by t=15.
    tokio::time::sleep(Duration::from_secs(20)).await;
    stop(tx, handle).await;

    let restarts = h
        .pipeline
        .metrics()
        .counter_value("at_task_restarts_total", &[("task", "source:stub")]);
    assert_eq!(restarts, 4);
    assert!(
        h.fills_count() >= 1,
        "item processed once the source recovered"
    );
    let alerts = h.alerts();
    let sup: Vec<_> = alerts
        .iter()
        .filter(|a| a.source == "platform.supervisor")
        .collect();
    assert_eq!(
        sup.len(),
        1,
        "rate limited to one alert in the window: {sup:#?}"
    );
    assert!(
        sup[0]
            .message
            .contains("source:stub failed 2 times in a row"),
        "{}",
        sup[0].message
    );
}

#[tokio::test(start_paused = true)]
async fn failing_feed_is_restarted_and_recovers() {
    let clock = Arc::new(SimClock::new(at_core::testkit::t0()));
    let feed = Arc::new(StubFeed {
        clock,
        start: at_core::testkit::t0(),
        prices: vec![111.0],
        fail: true.into(),
    });
    let h = harness_with(|c| c.alert_after_failures = 100, vec![feed.clone()]);
    let (tx, handle) = start(&h);
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert!(
        h.pipeline
            .metrics()
            .counter_value("at_task_restarts_total", &[("task", "feed:stubfeed")])
            >= 2
    );
    feed.fail.store(false, Ordering::SeqCst);
    tokio::time::sleep(Duration::from_secs(10)).await;
    assert_eq!(h.md.quote("BTCTRY").unwrap().last, 111.0);
    stop(tx, handle).await;
}

#[tokio::test(start_paused = true)]
async fn reconcile_runs_on_its_interval_and_mismatch_goes_reduce_only() {
    let h = harness_with(|c| c.reconcile_secs = 10, vec![]);
    h.exec.reconcile_ok.store(false, Ordering::SeqCst);
    let (tx, handle) = start(&h);
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert_eq!(
        h.risk.mode(),
        TradingMode::Normal,
        "first reconcile is one interval after start"
    );
    tokio::time::sleep(Duration::from_secs(10)).await;
    assert_eq!(h.risk.mode(), TradingMode::ReduceOnly);
    stop(tx, handle).await;
    assert!(h
        .alerts()
        .iter()
        .any(|a| a.source == "platform.reconcile" && a.severity == Severity::Critical));
}

#[tokio::test(start_paused = true)]
async fn kill_file_stops_trading_in_the_live_loop() {
    let h = harness_with(|c| c.tick_interval_secs = 1, vec![]);
    h.risk.ignore_mode.store(true, Ordering::SeqCst);
    let (tx, handle) = start(&h);
    tokio::time::sleep(Duration::from_secs(2)).await;
    std::fs::write(h.dir.path().join("KILL"), b"").unwrap();
    let before = h.exec.on_tick_calls.load(Ordering::SeqCst);
    h.item("after kill");
    tokio::time::sleep(Duration::from_secs(5)).await;
    stop(tx, handle).await;
    assert!(h.exec.submitted.lock().unwrap().is_empty());
    assert!(h.exec.on_tick_calls.load(Ordering::SeqCst) <= before + 1);
    assert_eq!(h.risk.mode(), TradingMode::Halted);
}

#[tokio::test(start_paused = true)]
async fn shutdown_before_any_work_is_clean() {
    let h = harness();
    let (tx, handle) = start(&h);
    stop(tx, handle).await;
    assert!(h.journal.verify_chain().is_ok());
}

impl Harness {
    fn fills_count(&self) -> usize {
        self.kinds().iter().filter(|k| *k == "fill").count()
    }
}
