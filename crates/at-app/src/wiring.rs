//! Builds the concrete layer objects from config and hands them to the platform pipeline.
//! This is the only place that knows every crate.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use at_core::{
    AssetUniverse, BrokerAdapter, Clock, Executor, HttpClient, InMemoryMarketData, MarketCalendar,
    MarketData, ReqwestHttp, RiskGate,
};
use at_exec::{ExecutionEngine, PaperBroker, StandardCalendar};
use at_ingest::{build_feeds, build_sources};
use at_platform::{Journal, Pipeline, PipelineParts};
use at_reason::{build_llm, LlmProvider, ReasoningEngine};
use at_risk::RiskEngine;
use at_verify::VerificationEngine;

use crate::config::AppConfig;

/// Everything `main` and the tests need to drive or inspect a running system.
pub struct System {
    pub pipeline: Arc<Pipeline>,
    pub verifier: Arc<VerificationEngine>,
    pub executor: Arc<ExecutionEngine>,
    pub risk: Arc<RiskEngine>,
    pub universe: Arc<AssetUniverse>,
    pub market_data: Arc<InMemoryMarketData>,
    pub journal_path: PathBuf,
}

pub fn default_http() -> anyhow::Result<Arc<dyn HttpClient>> {
    Ok(Arc::new(ReqwestHttp::new(
        Duration::from_secs(20),
        "autotrader/0.1 (paper trading)",
    )?))
}

/// HTTP client for the LLM: a local model needs a much longer timeout than web requests.
pub fn llm_http(
    cfg: &AppConfig,
    http: &Arc<dyn HttpClient>,
) -> anyhow::Result<Arc<dyn HttpClient>> {
    Ok(match cfg.reasoning.llm.provider {
        LlmProvider::Ollama => Arc::new(ReqwestHttp::new(
            Duration::from_secs(cfg.reasoning.llm.ollama_timeout_secs),
            "autotrader/0.1 (paper trading)",
        )?),
        _ => http.clone(),
    })
}

/// Build the whole system. `journal_override` replaces the configured journal path.
pub fn build(
    cfg: &AppConfig,
    clock: Arc<dyn Clock>,
    http: Arc<dyn HttpClient>,
    journal_override: Option<PathBuf>,
) -> anyhow::Result<System> {
    let universe = Arc::new(cfg.universe()?);
    let md = Arc::new(InMemoryMarketData::new());
    let md_dyn: Arc<dyn MarketData> = md.clone();
    let calendar: Arc<dyn MarketCalendar> = Arc::new(
        StandardCalendar::new(cfg.execution.calendar.clone()).context("building calendar")?,
    );

    let sources =
        build_sources(&cfg.ingest, http.clone(), clock.clone()).context("building sources")?;
    let feeds = build_feeds(&cfg.ingest, http.clone(), clock.clone()).context("building feeds")?;

    let verifier = Arc::new(
        VerificationEngine::new(cfg.verify.clone(), clock.clone()).context("building verifier")?,
    );

    let graph = cfg.load_graph(&universe)?;
    let llm =
        build_llm(&cfg.reasoning.llm, llm_http(cfg, &http)?).context("building LLM client")?;
    let reasoner = Arc::new(ReasoningEngine::new(
        cfg.reasoning.clone(),
        llm,
        graph,
        universe.clone(),
        md_dyn.clone(),
        clock.clone(),
    ));

    let risk = Arc::new(
        RiskEngine::new(
            cfg.risk.clone(),
            universe.clone(),
            md_dyn.clone(),
            calendar.clone(),
            clock.clone(),
        )
        .context("building risk engine")?,
    );

    // Paper trading only: no live adapter exists in this build. The execution engine's live
    // lock would refuse one anyway unless both the config and the environment acknowledge it.
    let paper: Arc<dyn BrokerAdapter> = Arc::new(PaperBroker::new(
        cfg.execution.paper.clone(),
        universe.clone(),
        md_dyn.clone(),
        calendar.clone(),
        clock.clone(),
    ));
    let executor = Arc::new(
        ExecutionEngine::new(
            cfg.execution.clone(),
            vec![paper],
            universe.clone(),
            md_dyn,
            calendar,
            clock.clone(),
        )
        .context("building execution engine")?,
    );

    std::fs::create_dir_all(&cfg.platform.data_dir)
        .with_context(|| format!("creating data dir {}", cfg.platform.data_dir.display()))?;
    let journal_path = journal_override
        .or_else(|| cfg.platform.journal_path.clone())
        .unwrap_or_else(|| cfg.platform.data_dir.join("journal.sqlite"));
    let journal = Journal::open(&journal_path)
        .with_context(|| format!("opening journal {}", journal_path.display()))?;

    let risk_gate: Arc<dyn RiskGate> = risk.clone();
    let exec_dyn: Arc<dyn Executor> = executor.clone();
    let parts = PipelineParts {
        verifier: verifier.clone(),
        reasoner,
        risk: risk_gate,
        executor: exec_dyn,
        sources,
        feeds,
        market_data: md.clone(),
        clock,
        journal,
        // Notifiers come from [platform.notifiers]; the pipeline builds them itself.
        notifiers: vec![],
        http,
    };
    let pipeline =
        Arc::new(Pipeline::new(parts, cfg.platform.clone()).context("building pipeline")?);
    Ok(System {
        pipeline,
        verifier,
        executor,
        risk,
        universe,
        market_data: md,
        journal_path,
    })
}

/// Where learned source weights are kept between runs.
pub fn credibility_path(cfg: &AppConfig) -> PathBuf {
    cfg.platform.data_dir.join("credibility.json")
}

/// Load learned source weights saved by a previous run. A missing file is fine (first run).
pub fn load_credibility(system: &System, path: &std::path::Path) -> anyhow::Result<usize> {
    if !path.exists() {
        return Ok(0);
    }
    let text =
        std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    let saved: std::collections::BTreeMap<String, [f64; 2]> =
        serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
    system.verifier.import_credibility(&saved)
}

/// Save learned source weights atomically (write a temp file, then rename over the old one).
pub fn save_credibility(system: &System, path: &std::path::Path) -> anyhow::Result<()> {
    let saved = system.verifier.export_credibility()?;
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_string_pretty(&saved)?)
        .with_context(|| format!("writing {}", tmp.display()))?;
    std::fs::rename(&tmp, path).with_context(|| format!("replacing {}", path.display()))?;
    Ok(())
}
