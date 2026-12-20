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
use at_ingest::build_feeds;
use at_platform::{Journal, Pipeline, PipelineParts};
use at_reason::{build_llm, LlmProvider, ReasoningEngine};
use at_risk::RiskEngine;
use at_verify::VerificationEngine;

use crate::config::AppConfig;

/// Everything `main` and the tests need to drive or inspect a running system.
pub struct System {
    pub pipeline: Arc<Pipeline>,
    pub verifier: Arc<VerificationEngine>,
    pub reasoner: Arc<ReasoningEngine>,
    pub executor: Arc<ExecutionEngine>,
    pub paper_broker: Arc<PaperBroker>,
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

    // Open the journal first: the sources start knowing which items were already handled.
    std::fs::create_dir_all(&cfg.platform.data_dir)
        .with_context(|| format!("creating data dir {}", cfg.platform.data_dir.display()))?;
    let journal_path = journal_override
        .or_else(|| cfg.platform.journal_path.clone())
        .unwrap_or_else(|| cfg.platform.data_dir.join("journal.sqlite"));
    let journal = Journal::open(&journal_path)
        .with_context(|| format!("opening journal {}", journal_path.display()))?;
    let seen = seen_keys_from_journal(&journal, cfg.ingest.seen_capacity)
        .context("reading already-handled items from the journal")?;
    let sources = at_ingest::build_sources_seeded(
        &cfg.ingest,
        http.clone(),
        clock.clone(),
        &at_ingest::process_env,
        seen,
    )
    .context("building sources")?;
    let feeds = build_feeds(&cfg.ingest, http.clone(), clock.clone()).context("building feeds")?;

    let verifier = Arc::new(
        VerificationEngine::new(cfg.verify.clone(), clock.clone()).context("building verifier")?,
    );

    let (graph, knowledge) = cfg.load_graph_and_knowledge(&universe, clock.now().date_naive())?;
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
    if let Some(k) = knowledge {
        reasoner.set_memory(k.memory);
    }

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
    let paper_broker = Arc::new(PaperBroker::new(
        cfg.execution.paper.clone(),
        universe.clone(),
        md_dyn.clone(),
        calendar.clone(),
        clock.clone(),
    ));
    let paper: Arc<dyn BrokerAdapter> = paper_broker.clone();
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

    let risk_gate: Arc<dyn RiskGate> = risk.clone();
    let exec_dyn: Arc<dyn Executor> = executor.clone();
    let parts = PipelineParts {
        verifier: verifier.clone(),
        reasoner: reasoner.clone(),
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
    pipeline.set_dashboard_assets(
        universe
            .iter()
            .map(|a| at_platform::AssetInfo {
                symbol: a.symbol.clone(),
                name: if a.name.is_empty() {
                    a.symbol.clone()
                } else {
                    a.name.clone()
                },
                class: snake(&a.class),
                venue: snake(&a.venue),
                currency: a.currency.clone(),
            })
            .collect(),
    );
    Ok(System {
        pipeline,
        verifier,
        reasoner,
        executor,
        paper_broker,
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

/// Continue from the last saved portfolio in the journal, if there is one: cash, holdings and
/// their marks go back into the ledger, the paper broker and the risk engine. Returns the
/// restored snapshot. Open orders at shutdown are not restored (they are simply dropped).
pub async fn restore_portfolio(
    system: &System,
) -> anyhow::Result<Option<at_core::PortfolioSnapshot>> {
    let last = system.pipeline.journal().tail(Some("snapshot"), 1)?;
    let Some(entry) = last.into_iter().next() else {
        return Ok(None);
    };
    let at_core::PipelineMessage::Snapshot(snap) = entry.message()? else {
        anyhow::bail!("journal entry {} is not a snapshot", entry.seq);
    };
    anyhow::ensure!(
        snap.base_currency == system.universe.base_currency(),
        "saved portfolio is in {}, but the config's base currency is {}",
        snap.base_currency,
        system.universe.base_currency()
    );
    for p in &snap.positions {
        anyhow::ensure!(
            system.universe.get(&p.symbol).is_some(),
            "saved portfolio holds {} which is no longer in the universe; add it back or start a fresh data_dir",
            p.symbol
        );
    }
    system.executor.restore_portfolio(&snap).await?;
    let holdings: Vec<(String, f64)> = snap
        .positions
        .iter()
        .map(|p| (p.symbol.clone(), p.quantity))
        .collect();
    system.paper_broker.restore(snap.cash, &holdings);
    let _ = system.risk.on_snapshot(&snap);
    Ok(Some(snap))
}

/// The snake_case name serde gives an enum value ("bist_equity").
fn snake<T: serde::Serialize>(v: &T) -> String {
    serde_json::to_value(v)
        .ok()
        .and_then(|j| j.as_str().map(String::from))
        .unwrap_or_default()
}

/// Where trades still waiting at shutdown are kept until the next start.
pub fn pending_path(cfg: &AppConfig) -> PathBuf {
    cfg.platform.data_dir.join("pending_trades.json")
}

/// Save the trades that are approved but not finished (atomic write).
pub async fn save_pending(
    executor: &ExecutionEngine,
    path: &std::path::Path,
) -> anyhow::Result<usize> {
    use at_core::Executor;
    let pending = executor.pending().await;
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_string_pretty(&pending)?)
        .with_context(|| format!("writing {}", tmp.display()))?;
    std::fs::rename(&tmp, path).with_context(|| format!("replacing {}", path.display()))?;
    Ok(pending.len())
}

/// Read the trades saved by [`save_pending`] and take out anything that filled after the save
/// (the journal has every fill), so a trade is never bought or sold twice across a crash.
pub fn load_pending(
    system: &System,
    path: &std::path::Path,
) -> anyhow::Result<Vec<at_core::PendingIntent>> {
    if !path.exists() {
        return Ok(Vec::new());
    }
    let text =
        std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    let saved: Vec<at_core::PendingIntent> =
        serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
    if saved.is_empty() {
        return Ok(saved);
    }
    let mut journaled: std::collections::HashMap<at_core::Id, f64> =
        std::collections::HashMap::new();
    for e in system.pipeline.journal().tail(Some("fill"), 5000)? {
        if let Ok(at_core::PipelineMessage::Fill(f)) = e.message() {
            *journaled.entry(f.intent_id).or_insert(0.0) += f.quantity;
        }
    }
    let mut out = Vec::new();
    for mut p in saved {
        let since_save = journaled.get(&p.intent.id).copied().unwrap_or(0.0) - p.filled_qty;
        if since_save > 0.0 {
            let left = system
                .universe
                .get(&p.intent.symbol)
                .map_or(0.0, |a| a.round_qty(p.intent.quantity - since_save));
            if left <= 0.0 {
                tracing::info!(intent = %p.intent.id, symbol = %p.intent.symbol, "waiting trade filled before the restart; not resubmitted");
                continue;
            }
            p.filled_qty += since_save;
            p.intent.quantity = left;
        }
        out.push(p);
    }
    Ok(out)
}

/// Dedup keys of the items already in the journal, by source id (newest `per_source` kept), so
/// a restarted source does not hand the same items to the pipeline again.
fn seen_keys_from_journal(
    journal: &Journal,
    per_source: usize,
) -> anyhow::Result<std::collections::BTreeMap<String, Vec<String>>> {
    let mut out: std::collections::BTreeMap<String, Vec<String>> = Default::default();
    // Newest first, so the per-source cap keeps the most recent keys.
    for e in journal.tail(Some("raw_item"), 50_000)?.into_iter().rev() {
        let item = &e.payload["data"];
        let Some(source) = item["source_id"].as_str() else {
            continue;
        };
        let family = source.split(':').next().unwrap_or(source).to_string();
        let keys = out.entry(family).or_default();
        if keys.len() >= per_source {
            continue;
        }
        match item["metadata"][at_ingest::DEDUP_KEY].as_str() {
            Some(k) => keys.push(k.to_string()),
            // Items journaled before keys were stored: their link was usually the key.
            None => {
                if let Some(u) = item["url"].as_str() {
                    keys.push(u.to_string());
                }
            }
        }
    }
    Ok(out)
}

/// Rebuild the verifier's story memory from the journal (items of the last `window_hours`, each
/// with the story id it got), so stories continue across a restart instead of starting over.
pub fn warm_start_verifier(
    system: &System,
    window_hours: u32,
) -> anyhow::Result<at_verify::WarmStart> {
    let journal = system.pipeline.journal();
    let since = system.pipeline.clock().now() - chrono::Duration::hours(i64::from(window_hours));
    let mut event_of: std::collections::HashMap<at_core::Id, at_core::Id> = Default::default();
    for e in journal.tail(Some("event_update"), 100_000)? {
        if e.at < since {
            continue;
        }
        if let Ok(at_core::PipelineMessage::EventUpdate(u)) = e.message() {
            event_of.insert(u.trigger_item.id, u.event.id);
        }
    }
    let mut history = Vec::new();
    for e in journal.tail(Some("raw_item"), 100_000)? {
        if e.at < since {
            continue;
        }
        if let Ok(at_core::PipelineMessage::RawItem(item)) = e.message() {
            let event = event_of.get(&item.id).copied();
            history.push((item, event));
        }
    }
    let mut learned = Vec::new();
    for e in journal.tail(Some("alert"), 100_000)? {
        if let Ok(at_core::PipelineMessage::Alert(a)) = e.message() {
            if a.source == "platform.outcomes" {
                learned.extend(a.related_ids.iter().copied());
            }
        }
    }
    system.verifier.warm_start(history, &learned)
}
