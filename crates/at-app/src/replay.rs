//! Deterministic replay of recorded news and prices through the full system.

use std::sync::Arc;

use anyhow::Context;
use at_core::{
    new_id, CheckResult, Clock, Executor, IntentKind, MarketData, OrderIntent, PipelineMessage,
    RiskDecision, Side, SimClock, Urgency, Verdict,
};
use at_platform::ReplayReport;
use chrono::Duration;

use crate::config::AppConfig;
use crate::wiring::{build, System};

pub struct ReplayOutcome {
    pub report: ReplayReport,
    pub system: System,
}

/// Run the `[replay]` section of `cfg` against a fresh journal at `journal`.
pub async fn run(
    cfg: &AppConfig,
    http: Arc<dyn at_core::HttpClient>,
    journal: std::path::PathBuf,
) -> anyhow::Result<ReplayOutcome> {
    let rc = cfg
        .replay
        .as_ref()
        .context("config has no [replay] section")?;
    anyhow::ensure!(
        !journal.exists(),
        "replay journal {} already exists; journals are append-only, pick a new path",
        journal.display()
    );
    let clock = Arc::new(SimClock::new(rc.from));
    let clock_dyn: Arc<dyn Clock> = clock.clone();
    let system = build(cfg, clock_dyn, http, Some(journal))?;

    // One tick at `from` loads prices, then the seed portfolio is bought.
    system.pipeline.tick().await;
    seed_portfolio(cfg, &system).await?;

    let step = Duration::seconds(i64::try_from(rc.step_secs).context("step_secs too large")?);
    let report = system
        .pipeline
        .run_replay(clock, rc.from, rc.to, step)
        .await?;
    Ok(ReplayOutcome { report, system })
}

/// Buy the configured seed positions through the executor, journaling a manual decision so the
/// audit trail shows they were set up by the operator, not by a signal.
async fn seed_portfolio(cfg: &AppConfig, system: &System) -> anyhow::Result<()> {
    let Some(rc) = &cfg.replay else { return Ok(()) };
    if rc.seed.is_empty() {
        return Ok(());
    }
    let now = system.pipeline.clock().now();
    let decision_id = new_id();
    let mut intents = Vec::new();
    for s in &rc.seed {
        let asset = system
            .universe
            .get(&s.symbol)
            .with_context(|| format!("seed symbol {} not in universe", s.symbol))?;
        let quote = system.market_data.quote(&s.symbol).with_context(|| {
            format!(
                "seed {}: no price at replay start; start the replay later",
                s.symbol
            )
        })?;
        let quantity = asset.round_qty(s.quantity);
        anyhow::ensure!(quantity > 0.0, "seed {}: quantity rounds to zero", s.symbol);
        intents.push(OrderIntent {
            id: new_id(),
            decision_id,
            signal_id: None,
            event_id: None,
            created_at: now,
            symbol: s.symbol.clone(),
            side: Side::Buy,
            quantity,
            kind: IntentKind::Increase,
            urgency: Urgency::Normal,
            reference_price: quote.mid(),
            limit_price: None,
            not_before: None,
            expires_at: now + Duration::days(7),
        });
    }
    let decision = RiskDecision {
        id: decision_id,
        signal_id: None,
        event_id: None,
        at: now,
        verdict: Verdict::Approved,
        reasons: vec!["replay seed portfolio (operator setup, not a signal)".into()],
        checks: vec![CheckResult {
            name: "operator_seed".into(),
            passed: true,
            detail: format!("{} seed positions", intents.len()),
        }],
        intents: intents.clone(),
    };
    let journal = system.pipeline.journal();
    journal.append(&PipelineMessage::RiskDecision(decision))?;
    for intent in intents {
        let report = system.executor.submit(intent).await?;
        for o in report.orders {
            journal.append(&PipelineMessage::Order(o))?;
        }
        for f in report.fills {
            journal.append(&PipelineMessage::Fill(f))?;
        }
    }
    Ok(())
}
