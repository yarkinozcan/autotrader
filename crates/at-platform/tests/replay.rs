mod common;

use std::sync::Arc;

use at_core::testkit::t0;
use at_core::*;
use chrono::Duration;
use common::*;

/// Harness whose feed follows the harness clock.
fn build() -> (Harness, Arc<StubFeed>) {
    use at_platform::{Journal, Pipeline, PipelineParts};
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(dir.path());
    let clock = Arc::new(SimClock::new(t0()));
    let dyn_clock: Arc<dyn Clock> = clock.clone();
    let md = Arc::new(InMemoryMarketData::new());
    let feed = Arc::new(StubFeed {
        clock: dyn_clock.clone(),
        start: t0(),
        prices: vec![100.0, 101.0, 102.0, 103.0, 99.0, 105.0],
        fail: Default::default(),
    });
    let verifier = Arc::new(StubVerifier::default());
    let risk = Arc::new(StubRisk::default());
    let exec = Arc::new(StubExecutor::new(md.clone(), dyn_clock.clone(), 10_000.0));
    let source = Arc::new(StubSource::new("stub", dyn_clock.clone()));
    let journal = Journal::open_in_memory().unwrap();
    let pipeline = Arc::new(
        Pipeline::new(
            PipelineParts {
                verifier: verifier.clone(),
                reasoner: Arc::new(StubReasoner),
                risk: risk.clone(),
                executor: exec.clone(),
                sources: vec![source.clone()],
                feeds: vec![feed.clone()],
                market_data: md.clone(),
                clock: dyn_clock,
                journal: journal.clone(),
                notifiers: vec![],
                http: Arc::new(CannedHttp::new()),
            },
            cfg,
        )
        .unwrap(),
    );
    // Items released by the replay source at minute 1 and 3.
    for (min, title) in [(1, "first"), (3, "second")] {
        source.push(at_core::testkit::raw_item(
            "stub",
            SourceKind::News,
            title,
            "b",
            t0() + Duration::minutes(min),
        ));
    }
    (
        Harness {
            pipeline,
            clock,
            verifier,
            risk,
            exec,
            md,
            journal,
            source,
            dir,
        },
        feed,
    )
}

#[tokio::test]
async fn replay_report_numbers() {
    let (h, _feed) = build();
    let rep = h
        .pipeline
        .run_replay(
            h.clock.clone(),
            t0(),
            t0() + Duration::minutes(5),
            Duration::minutes(1),
        )
        .await
        .unwrap();

    assert_eq!(rep.ticks, 6);
    assert_eq!(
        (rep.approved, rep.modified, rep.rejected, rep.fills),
        (2, 0, 0, 2)
    );
    assert_eq!(rep.messages["raw_item"], 2);
    assert_eq!(rep.messages["fill"], 2);
    assert_eq!(rep.messages["snapshot"], 6, "snapshot_secs=60 and step=60s");
    assert_eq!(rep.start_equity, 10_000.0);
    assert_eq!(rep.end_equity, 10_060.0); // 7960 cash + 20 * 105
    assert!((rep.total_return - 0.006).abs() < 1e-12);
    // Equity path 10000, 10000, 10010, 10020, 9940, 10060: peak 10020 -> trough 9940.
    assert!(
        (rep.max_drawdown - 80.0 / 10_020.0).abs() < 1e-12,
        "{}",
        rep.max_drawdown
    );
    assert!((rep.pnl_by_symbol["BTCTRY"] - 60.0).abs() < 1e-9);
    assert!(rep.alerts.is_empty());
    assert_eq!(rep.totals.items, 2);
    assert_eq!(rep.totals.fills, 2);
    assert_eq!(rep.totals.feed_updates, 6);
    h.journal.verify_chain().unwrap();
}

#[tokio::test]
async fn replay_is_deterministic() {
    let run = || async {
        let (h, _f) = build();
        h.pipeline
            .run_replay(
                h.clock.clone(),
                t0(),
                t0() + Duration::minutes(5),
                Duration::minutes(1),
            )
            .await
            .unwrap()
    };
    assert_eq!(run().await, run().await);
}

#[tokio::test]
async fn replay_collects_alerts_and_keeps_going() {
    let (h, _f) = build();
    h.source.push(at_core::testkit::raw_item(
        "stub",
        SourceKind::News,
        "VERIFIER_ERR x",
        "b",
        t0() + Duration::minutes(2),
    ));
    let rep = h
        .pipeline
        .run_replay(
            h.clock.clone(),
            t0(),
            t0() + Duration::minutes(5),
            Duration::minutes(1),
        )
        .await
        .unwrap();
    assert_eq!(rep.alerts.len(), 1);
    assert_eq!(rep.fills, 2, "the failing item did not stop later ones");
    assert_eq!(rep.totals.errors, 1);
}

#[tokio::test]
async fn replay_rejects_bad_arguments() {
    let (h, _f) = build();
    let other = Arc::new(SimClock::new(t0()));
    let end = t0() + Duration::minutes(1);
    let e = h
        .pipeline
        .run_replay(other, t0(), end, Duration::minutes(1))
        .await
        .unwrap_err();
    assert!(e.to_string().contains("pipeline's own clock"));
    assert!(h
        .pipeline
        .run_replay(h.clock.clone(), t0(), end, Duration::zero())
        .await
        .is_err());
    assert!(h
        .pipeline
        .run_replay(h.clock.clone(), end, t0(), Duration::minutes(1))
        .await
        .is_err());
    assert!(h
        .pipeline
        .run_replay(
            h.clock.clone(),
            t0(),
            t0() + Duration::days(36500 * 1000),
            Duration::milliseconds(1)
        )
        .await
        .is_err());
}
