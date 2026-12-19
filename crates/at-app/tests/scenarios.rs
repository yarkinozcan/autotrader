//! Acceptance test: the three scripted scenarios in config/replay.toml through the real wiring.
//! Prices are synthetic (scripts/gen_scenarios.py); assertions are about behaviour, not PnL.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use at_app::{replay, AppConfig};
use at_core::{
    CannedHttp, EventState, ExecStatus, Fill, IntentKind, PipelineMessage, RiskDecision, Side,
    Signal, Verdict,
};
use at_platform::Journal;

/// Tests run with the crate dir as cwd; config paths are relative to the repo root.
fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap()
}

struct Run {
    journal: Journal,
    messages: Vec<PipelineMessage>,
    report: at_platform::ReplayReport,
}

async fn run_scenarios() -> Run {
    let root = repo_root();
    std::env::set_current_dir(&root).unwrap();
    let mut cfg = AppConfig::load(&root.join("config/replay.toml")).unwrap();
    let dir = tempfile::tempdir().unwrap();
    cfg.platform.data_dir = dir.path().to_path_buf();
    let journal_path = dir.path().join("journal.sqlite");
    // No network: the replay config uses the rule-based model and file sources only.
    let http = Arc::new(CannedHttp::new());
    let out = replay::run(&cfg, http, journal_path.clone()).await.unwrap();
    let journal = out.system.pipeline.journal().clone();
    let mut messages = Vec::new();
    let mut from = 1;
    loop {
        let batch = journal.range(None, from, i64::MAX, 5_000).unwrap();
        let Some(last) = batch.last().map(|e| e.seq) else {
            break;
        };
        messages.extend(batch.iter().map(|e| e.message().unwrap()));
        from = last + 1;
    }
    // Keep the tempdir alive for the journal's lifetime.
    std::mem::forget(dir);
    Run {
        journal,
        messages,
        report: out.report,
    }
}

fn signals(run: &Run) -> Vec<&Signal> {
    run.messages
        .iter()
        .filter_map(|m| {
            if let PipelineMessage::Signal(s) = m {
                Some(s)
            } else {
                None
            }
        })
        .collect()
}
fn decisions(run: &Run) -> Vec<&RiskDecision> {
    run.messages
        .iter()
        .filter_map(|m| {
            if let PipelineMessage::RiskDecision(d) = m {
                Some(d)
            } else {
                None
            }
        })
        .collect()
}
fn fills(run: &Run) -> Vec<&Fill> {
    run.messages
        .iter()
        .filter_map(|m| {
            if let PipelineMessage::Fill(f) = m {
                Some(f)
            } else {
                None
            }
        })
        .collect()
}

/// Final state of each event and the titles of the items that triggered its updates.
fn events(run: &Run) -> BTreeMap<at_core::Id, (EventState, Vec<String>)> {
    let mut out: BTreeMap<at_core::Id, (EventState, Vec<String>)> = BTreeMap::new();
    for m in &run.messages {
        if let PipelineMessage::EventUpdate(u) = m {
            let e = out.entry(u.event.id).or_insert((u.event.state, vec![]));
            e.0 = u.event.state;
            e.1.push(u.trigger_item.title.clone());
        }
    }
    out
}

fn event_with_title<'a>(
    evs: &'a BTreeMap<at_core::Id, (EventState, Vec<String>)>,
    needle: &str,
) -> (&'a at_core::Id, &'a (EventState, Vec<String>)) {
    evs.iter()
        .find(|(_, (_, titles))| titles.iter().any(|t| t.contains(needle)))
        .unwrap_or_else(|| panic!("no event for {needle:?}; events: {evs:#?}"))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn scenarios_behave_as_specified() {
    let run = run_scenarios().await;
    let evs = events(&run);

    // --- Audit integrity ------------------------------------------------------------------
    let verified = run.journal.verify_chain().expect("hash chain intact");
    assert!(verified as usize >= run.messages.len());

    // --- A. TCMB rate hike: one event, rumor -> developing -> confirmed ---------------------
    let (rate_id, (rate_state, rate_titles)) = event_with_title(&evs, "Kulis: TCMB");
    assert_eq!(
        *rate_state,
        EventState::Confirmed,
        "rate event titles: {rate_titles:?}"
    );
    for needle in [
        "TCMB faiz artırımı kulisi",
        "Central bank weighing rate hike",
        "Politika faizi 250 baz puan",
    ] {
        assert!(
            rate_titles.iter().any(|t| t.contains(needle)),
            "{needle:?} not clustered into the rate event: {rate_titles:?}"
        );
    }
    let rate_sells: Vec<_> = fills(&run)
        .into_iter()
        .filter(|f| f.event_id == Some(*rate_id) && f.symbol == "FUND_LTB" && f.side == Side::Sell)
        .collect();
    assert!(!rate_sells.is_empty(), "the long bond fund was never sold");
    let first_sale = rate_sells.iter().map(|f| f.at).min().unwrap();
    // Rotation into the money market fund only after the sale filled, never before.
    for f in fills(&run)
        .into_iter()
        .filter(|f| f.event_id == Some(*rate_id) && f.symbol == "FUND_MM")
    {
        assert!(
            f.at >= first_sale,
            "FUND_MM bought at {} before the FUND_LTB sale at {first_sale}",
            f.at
        );
    }
    // TEFAS orders never carry a limit price (they execute at the next NAV).
    for m in &run.messages {
        if let PipelineMessage::Order(o) = m {
            if o.venue == at_core::Venue::Tefas {
                assert!(o.limit_price.is_none(), "TEFAS order with a limit: {o:?}");
            }
        }
    }

    // --- B. Quantum claim: debunked; nothing left attributed to it --------------------------
    let (q_id, (q_state, q_titles)) = event_with_title(&evs, "Polynomial-time quantum attack");
    assert_eq!(
        *q_state,
        EventState::Debunked,
        "quantum titles: {q_titles:?}"
    );
    assert!(
        q_titles.iter().any(|t| t.contains("Authors withdraw")),
        "denial did not match the claim"
    );
    let mut q_net: BTreeMap<String, f64> = BTreeMap::new();
    for f in fills(&run)
        .into_iter()
        .filter(|f| f.event_id == Some(*q_id))
    {
        *q_net.entry(f.symbol.clone()).or_default() += f.side.sign() * f.quantity;
    }
    for (sym, q) in &q_net {
        assert!(
            q.abs() < 1e-9,
            "debunked event still has {q} {sym} attributed"
        );
    }

    // --- C. Weekend conflict: confirmed; THYAO cut at Monday's BIST open despite the gap -----
    let (war_id, (war_state, war_titles)) = event_with_title(&evs, "Armed conflict breaks out");
    assert_eq!(
        *war_state,
        EventState::Confirmed,
        "war titles: {war_titles:?}"
    );
    assert!(
        war_titles.iter().any(|t| t.contains("Regional war")),
        "war corroboration not clustered"
    );
    let war_thyao: Vec<_> = fills(&run)
        .into_iter()
        .filter(|f| f.event_id == Some(*war_id) && f.symbol == "THYAO" && f.side == Side::Sell)
        .collect();
    assert!(
        !war_thyao.is_empty(),
        "THYAO reduction never filled after the weekend gap"
    );
    let monday_open = chrono::DateTime::parse_from_rfc3339("2026-11-09T07:00:00Z")
        .unwrap()
        .to_utc();
    assert!(
        war_thyao.iter().all(|f| f.at >= monday_open),
        "THYAO traded while BIST was closed"
    );

    // --- Noise never trades ------------------------------------------------------------------
    let (fair_id, _) = event_with_title(&evs, "technology fair");
    assert!(
        signals(&run).iter().all(|s| s.event_id != *fair_id),
        "the technology fair produced a signal"
    );

    // --- Rumors never add risk ---------------------------------------------------------------
    for d in decisions(&run) {
        for i in &d.intents {
            if let Some(sig) = signals(&run)
                .into_iter()
                .find(|s| Some(s.id) == d.signal_id)
            {
                if sig.event_state == EventState::Rumor {
                    assert_eq!(
                        i.kind,
                        IntentKind::Reduce,
                        "rumor decision produced {:?}",
                        i.kind
                    );
                }
            }
        }
        if d.verdict == Verdict::Rejected {
            assert!(d.intents.is_empty() && !d.reasons.is_empty());
        }
    }

    // --- Book stays sane: no negative cash or positions in any snapshot ------------------------
    for m in &run.messages {
        if let PipelineMessage::Snapshot(s) = m {
            assert!(s.cash >= -1e-6, "negative cash {} at {}", s.cash, s.at);
            for p in &s.positions {
                assert!(
                    p.quantity >= -1e-9,
                    "negative position {} {} at {}",
                    p.symbol,
                    p.quantity,
                    s.at
                );
            }
        }
    }

    // --- Every signal-driven fill traces back to the raw text that caused it -----------------
    for f in fills(&run).into_iter().filter(|f| f.event_id.is_some()) {
        let trace = run.journal.trace(f.id).unwrap();
        let kinds: BTreeSet<&str> = trace.entries.iter().map(|e| e.kind.as_str()).collect();
        for k in [
            "raw_item",
            "event_update",
            "signal",
            "risk_decision",
            "order",
            "fill",
        ] {
            assert!(
                kinds.contains(k),
                "trace of fill {} lacks {k}: {kinds:?}",
                f.id
            );
        }
    }

    // --- No execution failures --------------------------------------------------------------
    assert!(
        !run.report
            .alerts
            .iter()
            .any(|a| a.message.contains(&format!("{:?}", ExecStatus::Failed))),
        "execution failures: {:#?}",
        run.report.alerts
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn replay_is_deterministic() {
    fn shape(run: &Run) -> Vec<String> {
        // Everything except random ids: kinds, times, symbols, sides, quantities, prices, verdicts.
        run.messages
            .iter()
            .filter_map(|m| match m {
                PipelineMessage::Signal(s) => Some(format!(
                    "S {} {} {:?} {:.6}",
                    s.created_at, s.symbol, s.direction, s.confidence
                )),
                PipelineMessage::RiskDecision(d) => Some(format!(
                    "D {} {:?} {:?}",
                    d.at,
                    d.verdict,
                    d.intents
                        .iter()
                        .map(|i| (&i.symbol, i.side, i.quantity, i.kind, i.not_before))
                        .collect::<Vec<_>>()
                )),
                PipelineMessage::Fill(f) => Some(format!(
                    "F {} {} {:?} {} {:.6}",
                    f.at, f.symbol, f.side, f.quantity, f.price
                )),
                _ => None,
            })
            .collect()
    }
    let a = run_scenarios().await;
    let b = run_scenarios().await;
    assert_eq!(shape(&a), shape(&b));
    assert_eq!(a.report.end_equity, b.report.end_equity);
}
