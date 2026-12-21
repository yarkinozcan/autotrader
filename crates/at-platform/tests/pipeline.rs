mod common;

use std::sync::atomic::Ordering;
use std::sync::Arc;

use at_core::*;
use at_platform::{Journal, Pipeline, PipelineParts, PlatformConfig};
use common::*;

fn fills(h: &Harness) -> Vec<Fill> {
    h.journal
        .range(Some("fill"), 0, i64::MAX, 1000)
        .unwrap()
        .into_iter()
        .filter_map(|e| match e.message().unwrap() {
            PipelineMessage::Fill(f) => Some(f),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn full_chain_is_journaled_with_causality() {
    let h = harness();
    let item = h.item("Central bank raises rates");
    let st = h.pipeline.tick().await;

    assert_eq!(
        (st.items, st.event_updates, st.signals, st.decisions),
        (1, 1, 1, 1)
    );
    assert_eq!(
        (st.intents_submitted, st.orders, st.fills, st.errors),
        (1, 1, 1, 0)
    );
    assert_eq!(
        h.kinds(),
        [
            "raw_item",
            "event_update",
            "signal",
            "risk_decision",
            "order",
            "fill",
            "snapshot"
        ]
    );

    let fill = fills(&h).pop().unwrap();
    let trace = h.journal.trace(fill.id).unwrap();
    let kinds: Vec<&str> = trace.entries.iter().map(|e| e.kind.as_str()).collect();
    assert_eq!(
        kinds,
        [
            "raw_item",
            "event_update",
            "signal",
            "risk_decision",
            "order",
            "fill"
        ]
    );
    assert_eq!(trace.entries[0].id, item.id);
    // The same trace is reachable from the raw item.
    assert_eq!(h.journal.trace(item.id).unwrap().entries.len(), 6);
    assert_eq!(h.journal.verify_chain().unwrap(), 7);

    let m = h.pipeline.metrics().render();
    assert!(m.contains("at_items_total 1"), "{m}");
    assert!(m.contains("at_decisions_total{verdict=\"approved\"} 1"));
    assert!(m.contains("at_fills_total 1"));
    assert!(m.contains("at_stage_latency_seconds_count{stage=\"fill\"} 1"));
    assert_eq!(
        h.pipeline.metrics().gauge_value("at_equity", &[]),
        Some(10_000.0)
    );
}

#[tokio::test]
async fn each_signal_sees_a_fresh_snapshot_and_noise_is_dropped() {
    let h = harness();
    h.item("NOISE tick");
    h.item("first");
    h.item("second");
    let st = h.pipeline.tick().await;
    assert_eq!((st.items, st.event_updates, st.fills), (3, 2, 2));
    assert_eq!(h.exec.ledger.lock().unwrap().positions["BTCTRY"], 20.0);
    assert_eq!(h.risk.evaluations.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn snapshots_are_journaled_at_most_every_snapshot_secs() {
    let h = harness();
    for secs in [0, 10, 40, 20, 5] {
        h.advance(secs);
        h.pipeline.tick().await;
    }
    // t=0 and t=70 are >= 60s apart; the ticks between are not journaled.
    let n = h.kinds().iter().filter(|k| *k == "snapshot").count();
    assert_eq!(n, 2);
}

#[tokio::test]
async fn verifier_failures_are_isolated_alerted_and_rate_limited() {
    let h = harness();
    h.item("VERIFIER_ERR 1");
    h.item("VERIFIER_PANIC");
    h.item("VERIFIER_ERR 2");
    h.item("VERIFIER_ERR 3");
    h.item("healthy");
    let st = h.pipeline.tick().await;
    assert_eq!(st.errors, 4);
    assert_eq!(st.fills, 1, "the healthy item still went through");
    let alerts = h.alerts();
    // One error alert + one panic alert; the two later errors were suppressed.
    assert_eq!(alerts.len(), 2, "{alerts:#?}");
    assert!(alerts
        .iter()
        .any(|a| a.severity == Severity::Warning && a.message.contains("verifier exploded")));
    assert!(alerts
        .iter()
        .any(|a| a.severity == Severity::Critical && a.message.contains("verifier panicked")));
    assert_eq!(
        h.pipeline
            .metrics()
            .counter_value("at_alerts_suppressed_total", &[]),
        2
    );
    assert_eq!(
        h.pipeline
            .metrics()
            .counter_value("at_stage_errors_total", &[("stage", "verifier")]),
        4
    );

    // After the window the alert is re-emitted and reports how many were suppressed.
    h.advance(301);
    h.item("VERIFIER_ERR 4");
    h.pipeline.tick().await;
    let last = h.alerts().pop().unwrap();
    assert!(
        last.message.contains("(2 similar alerts suppressed)"),
        "{}",
        last.message
    );
    // Alert links to the offending item so the trace shows it.
    assert_eq!(
        h.journal
            .trace(last.related_ids[0])
            .unwrap()
            .entries
            .last()
            .unwrap()
            .kind,
        "alert"
    );
    h.journal.verify_chain().unwrap();
}

#[tokio::test]
async fn reasoner_failure_keeps_the_event_and_continues() {
    let h = harness();
    h.item("REASONER_ERR boom");
    h.item("fine");
    let st = h.pipeline.tick().await;
    assert_eq!(
        (st.event_updates, st.signals, st.fills, st.errors),
        (2, 1, 1, 1)
    );
    assert!(h.alerts()[0].message.starts_with("reasoner failed"));
}

#[tokio::test]
async fn executor_error_and_panic_are_isolated_and_linked_to_the_intent() {
    let h = harness();
    h.item("EXEC_ERR");
    h.item("EXEC_PANIC");
    h.item("fine");
    let st = h.pipeline.tick().await;
    assert_eq!(st.errors, 2);
    assert_eq!(st.fills, 1);
    assert_eq!(st.intents_submitted, 3);
    let alert = h
        .alerts()
        .into_iter()
        .find(|a| a.message.contains("broker connection refused"))
        .unwrap();
    assert_eq!(alert.related_ids.len(), 2);
    // Tracing from the decision shows the decision followed by the failure alert.
    let decision_id = alert.related_ids[1];
    let kinds: Vec<String> = h
        .journal
        .trace(decision_id)
        .unwrap()
        .entries
        .iter()
        .map(|e| e.kind.clone())
        .collect();
    assert_eq!(
        kinds,
        [
            "raw_item",
            "event_update",
            "signal",
            "risk_decision",
            "alert"
        ]
    );
}

#[tokio::test]
async fn execution_rejections_alert_and_schedules_are_noted() {
    let h = harness();
    h.item("EXEC_REJECT");
    h.item("EXEC_SCHEDULE");
    h.pipeline.tick().await;
    let alerts = h.alerts();
    assert!(alerts.iter().any(|a| a.severity == Severity::Warning
        && a.message.contains("execution rejected: venue closed")));
    let note = alerts
        .iter()
        .find(|a| a.message.contains("Scheduled"))
        .unwrap();
    assert_eq!(note.severity, Severity::Info);
}

#[tokio::test]
async fn debunk_goes_through_on_event_update_and_traces_back_to_the_item() {
    let h = harness();
    let item = h.item("DEBUNK rumor");
    let st = h.pipeline.tick().await;
    assert_eq!((st.signals, st.decisions, st.fills), (0, 1, 1));
    let f = fills(&h).pop().unwrap();
    assert_eq!(f.side, Side::Sell);
    let t = h.journal.trace(f.id).unwrap();
    assert_eq!(t.entries.first().unwrap().id, item.id);
    assert_eq!(t.entries.last().unwrap().id, f.id);
    assert!(t.of_kind("signal").next().is_none());
}

#[tokio::test]
async fn risk_rejection_is_journaled_and_nothing_is_submitted() {
    let h = harness();
    h.item("RISK_REJECT");
    let st = h.pipeline.tick().await;
    assert_eq!((st.decisions, st.intents_submitted, st.fills), (1, 0, 0));
    assert!(h.exec.submitted.lock().unwrap().is_empty());
    assert_eq!(
        h.pipeline
            .metrics()
            .counter_value("at_decisions_total", &[("verdict", "rejected")]),
        1
    );
}

#[tokio::test]
async fn rejected_decision_with_intents_is_never_submitted() {
    let h = harness();
    h.risk.rejected_with_intents.store(true, Ordering::SeqCst);
    h.item("RISK_REJECT");
    h.pipeline.tick().await;
    assert!(h.exec.submitted.lock().unwrap().is_empty());
    assert!(h
        .alerts()
        .iter()
        .any(|a| a.message.contains("attached intents")));
}

#[tokio::test]
async fn kill_switch_activation_halts_and_blocks_submits() {
    let h = harness();
    h.risk.ignore_mode.store(true, Ordering::SeqCst); // a misbehaving gate must not matter
    assert!(h.pipeline.halt("test halt").await);
    assert!(!h.pipeline.halt("again").await);
    assert_eq!(h.risk.mode(), TradingMode::Halted);
    assert!(h.dir.path().join("KILL").exists());
    let crit: Vec<_> = h
        .alerts()
        .into_iter()
        .filter(|a| a.severity == Severity::Critical)
        .collect();
    assert_eq!(crit.len(), 1, "announced exactly once");
    assert!(crit[0].message.contains("test halt"));

    h.item("anything");
    let st = h.pipeline.tick().await;
    assert_eq!(
        (
            st.signals,
            st.decisions,
            st.intents_blocked,
            st.intents_submitted,
            st.fills
        ),
        (1, 1, 1, 0, 0)
    );
    assert!(h.exec.submitted.lock().unwrap().is_empty());
    assert_eq!(
        h.exec.on_tick_calls.load(Ordering::SeqCst),
        0,
        "no executor ticks while halted"
    );
    assert!(h
        .alerts()
        .iter()
        .any(|a| a.message.contains("not submitted: kill switch active")));
    assert_eq!(
        h.pipeline
            .metrics()
            .gauge_value("at_kill_switch_active", &[]),
        Some(1.0)
    );
}

#[tokio::test]
async fn kill_file_created_by_an_operator_is_detected_on_the_next_tick() {
    let h = harness();
    h.risk.ignore_mode.store(true, Ordering::SeqCst);
    h.pipeline.tick().await;
    assert_eq!(h.risk.mode(), TradingMode::Normal);
    std::fs::write(h.dir.path().join("KILL"), b"").unwrap();
    h.item("late item");
    let st = h.pipeline.tick().await;
    assert_eq!(h.risk.mode(), TradingMode::Halted);
    assert_eq!((st.intents_blocked, st.fills), (1, 0));
    assert!(h
        .alerts()
        .iter()
        .any(|a| a.severity == Severity::Critical && a.source == "platform.kill_switch"));
}

#[tokio::test]
async fn existing_kill_file_halts_at_construction() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("KILL"), b"").unwrap();
    let clock = Arc::new(SimClock::new(at_core::testkit::t0()));
    let md = Arc::new(InMemoryMarketData::new());
    let risk = Arc::new(StubRisk::default());
    let parts = PipelineParts {
        verifier: Arc::new(StubVerifier::default()),
        reasoner: Arc::new(StubReasoner),
        risk: risk.clone(),
        executor: Arc::new(StubExecutor::new(md.clone(), clock.clone(), 1.0)),
        sources: vec![],
        feeds: vec![],
        market_data: md,
        clock,
        journal: Journal::open_in_memory().unwrap(),
        notifiers: vec![],
        http: Arc::new(CannedHttp::new()),
    };
    let _p = Pipeline::new(parts, common::test_config(dir.path())).unwrap();
    assert_eq!(risk.mode(), TradingMode::Halted);
}

#[tokio::test]
async fn journal_failure_fails_closed_and_engages_the_kill_switch() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("journal.sqlite");
    let h = harness_with(|c| c.journal_path = Some(path.clone()), vec![]);
    // Sabotage the journal from a second connection (disk full, read-only volume, ...).
    let other = rusqlite::Connection::open(&path).unwrap();
    other
        .execute_batch("CREATE TRIGGER sabotage BEFORE INSERT ON journal BEGIN SELECT RAISE(ABORT, 'disk full'); END;")
        .unwrap();
    for i in 0..4 {
        h.item(&format!("item {i}"));
    }
    let st = h.pipeline.tick().await;
    assert_eq!(st.items, 4);
    assert_eq!(
        h.verifier.calls.load(Ordering::SeqCst),
        0,
        "unjournaled items are not processed"
    );
    assert!(
        h.pipeline.kill_switch().is_active(),
        "kill switch must engage after repeated journal failures"
    );
    assert_eq!(h.risk.mode(), TradingMode::Halted);
    assert!(h.exec.submitted.lock().unwrap().is_empty());
    assert!(
        h.pipeline
            .metrics()
            .counter_value("at_journal_failures_total", &[])
            >= 3
    );
}

#[tokio::test]
async fn risk_snapshot_alerts_are_journaled_and_rate_limited() {
    let h = harness();
    *h.risk.snapshot_alerts.lock().unwrap() = vec![Alert::new(
        h.clock.now(),
        Severity::Critical,
        "risk.circuit_breaker",
        "daily drawdown 4%",
    )];
    h.pipeline.tick().await;
    h.advance(10);
    // The risk engine emits a fresh alert (new id) on every snapshot while the breaker is tripped.
    *h.risk.snapshot_alerts.lock().unwrap() = vec![Alert::new(
        h.clock.now(),
        Severity::Critical,
        "risk.circuit_breaker",
        "daily drawdown 4%",
    )];
    h.pipeline.tick().await;
    let n = h
        .alerts()
        .iter()
        .filter(|a| a.source == "risk.circuit_breaker")
        .count();
    assert_eq!(n, 1);
}

#[tokio::test]
async fn reconcile_mismatch_goes_reduce_only_and_ok_is_quiet() {
    let h = harness();
    h.pipeline.reconcile().await;
    assert_eq!(h.risk.mode(), TradingMode::Normal);
    assert!(h.alerts().is_empty());

    h.exec.reconcile_ok.store(false, Ordering::SeqCst);
    h.pipeline.reconcile().await;
    assert_eq!(h.risk.mode(), TradingMode::ReduceOnly);
    let a = h.alerts().pop().unwrap();
    assert_eq!(a.severity, Severity::Critical);
    assert!(a.message.contains("BTCTRY"));

    // Never downgrades a halt.
    h.risk.set_mode(TradingMode::Halted, "x");
    h.advance(400);
    h.pipeline.reconcile().await;
    assert_eq!(h.risk.mode(), TradingMode::Halted);
}

#[tokio::test]
async fn feeds_write_market_data_and_failing_feeds_do_not_stop_the_tick() {
    // The feed only reads the time to pick a scripted price, so its own clock is fine here.
    let feed_clock = Arc::new(SimClock::new(at_core::testkit::t0()));
    let feed = Arc::new(StubFeed {
        clock: feed_clock,
        start: at_core::testkit::t0(),
        prices: vec![123.0],
        fail: Default::default(),
    });
    let h = harness_with(|_| {}, vec![feed.clone()]);
    let st = h.pipeline.tick().await;
    assert_eq!(st.feed_updates, 1);
    feed.fail.store(true, Ordering::SeqCst);
    h.item("still works");
    let st = h.pipeline.tick().await;
    assert_eq!((st.feed_updates, st.errors, st.fills), (0, 1, 1));
}

#[tokio::test]
async fn construction_validates_config_and_required_env() {
    let dir = tempfile::tempdir().unwrap();
    let mk = |cfg: PlatformConfig| {
        let clock = Arc::new(SimClock::new(at_core::testkit::t0()));
        let md = Arc::new(InMemoryMarketData::new());
        Pipeline::new(
            PipelineParts {
                verifier: Arc::new(StubVerifier::default()),
                reasoner: Arc::new(StubReasoner),
                risk: Arc::new(StubRisk::default()),
                executor: Arc::new(StubExecutor::new(md.clone(), clock.clone(), 1.0)),
                sources: vec![],
                feeds: vec![],
                market_data: md,
                clock,
                journal: Journal::open_in_memory().unwrap(),
                notifiers: vec![],
                http: Arc::new(CannedHttp::new()),
            },
            cfg,
        )
    };
    let mut cfg = common::test_config(dir.path());
    assert!(mk(cfg.clone()).is_ok());
    cfg.tick_interval_secs = 0;
    assert!(mk(cfg.clone()).is_err());
    cfg.tick_interval_secs = 5;
    cfg.notifiers.telegram.enabled = true;
    cfg.notifiers.telegram.token_env = "AT_PLATFORM_TEST_DEFINITELY_UNSET_TOKEN".into();
    let err = format!("{:#}", mk(cfg).err().unwrap());
    assert!(
        err.contains("AT_PLATFORM_TEST_DEFINITELY_UNSET_TOKEN"),
        "{err}"
    );
}

#[tokio::test]
async fn health_tracks_tick_age() {
    let h = harness();
    assert!(h.pipeline.health().ok, "grace period before the first tick");
    h.advance(16);
    assert!(!h.pipeline.health().ok);
    h.pipeline.tick().await;
    let hs = h.pipeline.health();
    assert!(hs.ok && hs.last_tick_at.is_some());
    h.advance(14);
    assert!(h.pipeline.health().ok);
    h.advance(1);
    assert!(!h.pipeline.health().ok);
}

#[tokio::test]
async fn resolved_events_feed_source_learning() {
    let h = harness_with(|c| c.outcomes.enabled = true, vec![]);
    h.item("healthy");
    h.pipeline.tick().await;
    let alerts = h.alerts();
    let learning: Vec<_> = alerts
        .iter()
        .filter(|a| a.source == "platform.outcomes")
        .collect();
    assert_eq!(learning.len(), 1, "{alerts:#?}");
    assert!(
        learning[0].message.contains("judged accurate"),
        "{}",
        learning[0].message
    );
    assert_eq!(
        learning[0].related_ids.len(),
        1,
        "the verdict links to its event"
    );
    assert_eq!(
        h.pipeline.metrics().counter_value("at_outcomes_total", &[]),
        1
    );
    // Judged once: another tick adds nothing.
    h.pipeline.tick().await;
    assert_eq!(
        h.alerts()
            .iter()
            .filter(|a| a.source == "platform.outcomes")
            .count(),
        1
    );
}

#[tokio::test]
async fn slow_news_processing_reads_as_busy_not_dead() {
    let h = harness();
    h.pipeline.tick().await;
    let item = h.item("VERIFIER_SLOW story");
    let p = h.pipeline.clone();
    let work = tokio::spawn(async move { p.process_item(item).await });
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    // 20 s without a finished cycle (> 3 x 5 s), but an item is in progress: healthy and busy.
    h.advance(20);
    let health = h.pipeline.health();
    assert!(health.busy);
    assert!(health.ok, "{health:?}");
    work.await.unwrap();
    // Done and still no cycle: now it really is stale.
    let health = h.pipeline.health();
    assert!(!health.busy);
    assert!(!health.ok);
}

#[tokio::test]
async fn game_mode_holds_news_for_the_ai_and_catches_up_on_resume() {
    let h = harness();
    h.pipeline.set_ai_paused(true);
    h.item("Central bank raises rates");
    let st = h.pipeline.tick().await;
    assert_eq!(
        (st.items, st.event_updates, st.signals),
        (1, 1, 0),
        "no AI while paused"
    );
    let health = h.pipeline.health();
    assert!(health.ai_paused);
    assert_eq!(health.held_for_ai, 1);

    h.pipeline.set_ai_paused(false);
    let st = h.pipeline.housekeeping_cycle().await;
    assert_eq!(
        (st.signals, st.fills),
        (1, 1),
        "held story analysed and traded after resume"
    );
    assert_eq!(h.pipeline.health().held_for_ai, 0);
}

#[tokio::test]
async fn game_mode_drops_held_news_older_than_six_hours() {
    let h = harness();
    h.pipeline.set_ai_paused(true);
    h.item("Central bank raises rates");
    h.pipeline.tick().await;
    h.advance(7 * 3600);
    h.pipeline.set_ai_paused(false);
    let st = h.pipeline.housekeeping_cycle().await;
    assert_eq!(st.signals, 0);
    assert_eq!(h.pipeline.health().held_for_ai, 0);
}

#[tokio::test]
async fn an_idea_rejected_for_an_old_price_waits_for_a_fresh_one() {
    let h = harness();
    h.risk.stale_quote.store(true, Ordering::SeqCst);
    h.item("Banks rally at the open");
    let st = h.pipeline.tick().await;
    assert_eq!((st.signals, st.fills), (1, 0), "rejected: price too old");

    // No new price yet: still waiting, nothing traded.
    h.advance(60);
    let st = h.pipeline.housekeeping_cycle().await;
    assert_eq!(st.fills, 0);

    // A fresh price arrives (the delayed market's first price of the day).
    h.risk.stale_quote.store(false, Ordering::SeqCst);
    h.advance(60);
    h.md.set_price("BTCTRY", 101.0, h.clock.now());
    let st = h.pipeline.housekeeping_cycle().await;
    assert_eq!(st.fills, 1, "re-checked with the fresh price and traded");

    // Handled once only.
    h.advance(60);
    h.md.set_price("BTCTRY", 102.0, h.clock.now());
    let st = h.pipeline.housekeeping_cycle().await;
    assert_eq!(st.fills, 0);
}

#[tokio::test]
async fn a_waiting_idea_is_dropped_after_thirty_minutes_without_a_fresh_price() {
    let h = harness();
    h.risk.stale_quote.store(true, Ordering::SeqCst);
    h.item("Banks rally at the open");
    h.pipeline.tick().await;
    h.advance(31 * 60);
    h.pipeline.housekeeping_cycle().await;
    h.risk.stale_quote.store(false, Ordering::SeqCst);
    h.md.set_price("BTCTRY", 101.0, h.clock.now());
    let st = h.pipeline.housekeeping_cycle().await;
    assert_eq!(st.fills, 0, "waited too long: dropped");
}
