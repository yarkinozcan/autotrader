//! `autotrader` command-line entry point. Paper trading only in this build.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Context;
use at_app::{build, default_http, replay, AppConfig};
use at_core::{Clock, SimClock, SystemClock};
use at_platform::{Journal, KillSwitch};
use clap::{Parser, Subcommand};
use tracing_subscriber::EnvFilter;

#[derive(Parser)]
#[command(
    name = "autotrader",
    version,
    about = "Event-driven trading system (paper trading build)"
)]
struct Cli {
    /// Log as JSON lines instead of human-readable text.
    #[arg(long, global = true)]
    json_logs: bool,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Parse and validate a config, build every component, and print a summary. Trades nothing.
    CheckConfig {
        #[arg(short, long, default_value = "config/autotrader.toml")]
        config: PathBuf,
    },
    /// Run the live paper-trading loop and the ops API until Ctrl-C.
    Run {
        #[arg(short, long, default_value = "config/autotrader.toml")]
        config: PathBuf,
    },
    /// Replay recorded news and prices through the full system on a simulated clock.
    Replay {
        #[arg(short, long, default_value = "config/replay.toml")]
        config: PathBuf,
        /// New journal file for this run (default: <data_dir>/replay-<wall-clock time>.sqlite).
        #[arg(long)]
        journal: Option<PathBuf>,
        /// Also write the report as JSON to this file.
        #[arg(long)]
        report: Option<PathBuf>,
    },
    /// Send one small test request to the configured LLM (Claude, Ollama or rule-based) and print the answer.
    TestLlm {
        #[arg(short, long, default_value = "config/autotrader.toml")]
        config: PathBuf,
    },
    /// Show how each pattern held up against price history (and whether its rule is on).
    Patterns {
        #[arg(short, long, default_value = "config/autotrader.toml")]
        config: PathBuf,
    },
    /// Show every news source's starting weight and what it has learned so far.
    Sources {
        #[arg(short, long, default_value = "config/autotrader.toml")]
        config: PathBuf,
    },
    /// Log in to Telegram once with your own account, to read public channels.
    TelegramLogin {
        #[arg(short, long, default_value = "config/autotrader.toml")]
        config: PathBuf,
    },
    /// End the Telegram session (removes it from your Telegram devices) and delete the file.
    TelegramLogout {
        #[arg(short, long, default_value = "config/autotrader.toml")]
        config: PathBuf,
    },
    /// Print the causal chain (raw item -> event -> signal -> decision -> order -> fill) for any id.
    Trace {
        #[arg(long)]
        journal: PathBuf,
        id: uuid::Uuid,
    },
    /// Recompute the journal's hash chain and report the first broken entry, if any.
    VerifyJournal {
        #[arg(long)]
        journal: PathBuf,
    },
    /// Engage the kill switch: a running process halts all trading at its next tick.
    Halt {
        #[arg(long, default_value = "data")]
        data_dir: PathBuf,
        #[arg(long, default_value = "operator halt from CLI")]
        reason: String,
    },
    /// Remove the kill-switch file. A process that already halted stays halted until restarted.
    Resume {
        #[arg(long, default_value = "data")]
        data_dir: PathBuf,
    },
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    if cli.json_logs {
        tracing_subscriber::fmt()
            .with_env_filter(filter)
            .json()
            .init();
    } else {
        tracing_subscriber::fmt().with_env_filter(filter).init();
    }

    match cli.command {
        Command::CheckConfig { config } => check_config(&config),
        Command::Run { config } => run(&config).await,
        Command::Replay {
            config,
            journal,
            report,
        } => run_replay(&config, journal, report).await,
        Command::TestLlm { config } => test_llm(&config).await,
        Command::Sources { config } => sources(&config),
        Command::Patterns { config } => {
            let cfg = AppConfig::load(&config)?;
            anyhow::ensure!(
                cfg.knowledge.enabled,
                "[knowledge] is not enabled in {}",
                config.display()
            );
            let k = at_app::knowledge::build_knowledge(
                &cfg.knowledge,
                &cfg.platform.data_dir,
                chrono::Utc::now().date_naive(),
            )?;
            at_app::knowledge::print_report(&k);
            Ok(())
        }
        Command::TelegramLogin { config } => telegram_login(&config).await,
        Command::TelegramLogout { config } => telegram_logout(&config).await,
        Command::Trace { journal, id } => {
            let j = open_existing_journal(&journal)?;
            println!("{}", j.trace(id)?.to_text());
            Ok(())
        }
        Command::VerifyJournal { journal } => {
            let j = open_existing_journal(&journal)?;
            match j.verify_chain() {
                Ok(n) => {
                    println!("journal intact: {n} entries verified");
                    Ok(())
                }
                Err(e) => anyhow::bail!("journal verification FAILED: {e}"),
            }
        }
        Command::Halt { data_dir, reason } => {
            let ks = KillSwitch::new(&data_dir);
            ks.activate(&reason, SystemClock.now());
            println!("kill switch engaged: {}", ks.file_path().display());
            Ok(())
        }
        Command::Resume { data_dir } => {
            if KillSwitch::resume_file(&data_dir)? {
                println!("kill switch file removed. Restart the process to resume trading.");
            } else {
                println!("no kill switch file in {}", data_dir.display());
            }
            Ok(())
        }
    }
}

fn open_existing_journal(path: &Path) -> anyhow::Result<Journal> {
    anyhow::ensure!(path.exists(), "journal {} does not exist", path.display());
    Journal::open(path)
}

fn check_config(path: &Path) -> anyhow::Result<()> {
    let cfg = AppConfig::load(path)?;
    // Build against a throwaway journal and a simulated clock: no network, nothing persisted.
    let tmp =
        std::env::temp_dir().join(format!("autotrader-check-{}.sqlite", uuid::Uuid::new_v4()));
    let clock: Arc<dyn Clock> = Arc::new(SimClock::new(SystemClock.now()));
    let built = build(&cfg, clock, default_http()?, Some(tmp.clone()));
    let _ = std::fs::remove_file(&tmp);
    let system = built?;
    println!("config OK: {}", path.display());
    println!("  assets: {}", system.universe.iter().count());
    println!(
        "  sources: {} enabled",
        cfg.ingest.sources.iter().filter(|s| s.enabled()).count()
    );
    println!(
        "  feeds: {} enabled",
        cfg.ingest.feeds.iter().filter(|f| f.enabled()).count()
    );
    println!("  llm provider: {:?}", cfg.reasoning.llm.provider);
    println!(
        "  execution mode: {:?} (paper broker only in this build)",
        cfg.execution.mode
    );
    println!("  data dir: {}", cfg.platform.data_dir.display());
    Ok(())
}

async fn run(path: &Path) -> anyhow::Result<()> {
    let cfg = AppConfig::load(path)?;
    let clock: Arc<dyn Clock> = Arc::new(SystemClock);
    let http = default_http()?;
    // Price history for the pattern checks and episode memory (cached; refreshed when stale).
    if cfg.knowledge.enabled {
        let dir = at_app::knowledge::history_dir(&cfg.platform.data_dir);
        match tokio::time::timeout(
            std::time::Duration::from_secs(180),
            at_app::knowledge::refresh_history(&cfg.knowledge, &http, &dir),
        )
        .await
        {
            Ok(n) => tracing::info!(updated = n, "price history ready"),
            Err(_) => tracing::warn!("price history refresh took too long; using the cached copy"),
        }
    }
    let system = build(&cfg, clock, http.clone(), None)?;
    if cfg.knowledge.enabled {
        match at_app::knowledge::build_knowledge(
            &cfg.knowledge,
            &cfg.platform.data_dir,
            chrono::Utc::now().date_naive(),
        ) {
            Ok(k) => {
                let path = cfg.platform.data_dir.join("patterns-report.txt");
                let _ = std::fs::write(&path, at_app::knowledge::format_report(&k));
                let on = k.reports.iter().filter(|r| r.weight_scale > 0.0).count();
                tracing::info!(patterns = k.reports.len(), rules_on = on, episodes = k.memory.episodes.len(), report = %path.display(), "learned from history");
            }
            Err(e) => {
                tracing::warn!(error = %format!("{e:#}"), "could not check patterns against history")
            }
        }
    }
    tracing::info!(journal = %system.journal_path.display(), "starting paper trading");
    match at_app::restore_portfolio(&system).await {
        Ok(Some(s)) => tracing::info!(
            equity = s.equity,
            cash = s.cash,
            holdings = s.positions.len(),
            saved_at = %s.at,
            "continuing from the saved portfolio"
        ),
        Ok(None) => tracing::info!("no saved portfolio: starting with the configured cash"),
        Err(e) => anyhow::bail!("could not restore the saved portfolio: {e:#}"),
    }
    let cred_path = at_app::credibility_path(&cfg);
    match at_app::load_credibility(&system, &cred_path) {
        Ok(n) => {
            tracing::info!(sources = n, path = %cred_path.display(), "loaded learned source weights")
        }
        Err(e) => {
            tracing::warn!(error = %format!("{e:#}"), "could not load learned source weights; starting from priors")
        }
    }

    match at_app::warm_start_verifier(&system, cfg.verify.window_hours) {
        Ok(w) => tracing::info!(
            items = w.items,
            stories = w.active_events,
            "rebuilt the story memory from the journal"
        ),
        Err(e) => {
            tracing::warn!(error = %format!("{e:#}"), "could not rebuild the story memory; stories start over")
        }
    }
    // Trades that were still waiting when the engine last stopped.
    let pend_path = at_app::pending_path(&cfg);
    match at_app::load_pending(&system, &pend_path) {
        Ok(p) if !p.is_empty() => {
            let (back, dropped) = system.pipeline.carry_over(p).await;
            tracing::info!(
                resubmitted = back,
                dropped,
                "carried waiting trades over the restart"
            );
        }
        Ok(_) => {}
        Err(e) => {
            tracing::warn!(error = %format!("{e:#}"), "could not read the saved waiting trades; they are dropped")
        }
    }

    // Fast breakout strategy (rule-based, real-time crypto prices, own budget). On start and then
    // daily it downloads minute history and re-runs the history test; it only opens trades while
    // that test is profitable after costs. State: momentum.json; report: momentum-backtest.txt.
    let momentum = if cfg.momentum.enabled {
        let trader = std::sync::Arc::new(at_platform::momentum_live::MomentumTrader::new(
            cfg.momentum.clone(),
            system.universe.clone(),
            system.pipeline.clone(),
        ));
        let path = cfg.platform.data_dir.join("momentum.json");
        if let Ok(text) = std::fs::read_to_string(&path) {
            match serde_json::from_str(&text) {
                Ok(state) => trader.restore(state),
                Err(e) => {
                    tracing::warn!(error = %e, "could not read momentum.json; starting fresh")
                }
            }
        }
        Some((trader, path))
    } else {
        None
    };
    // Game mode: an AI_PAUSED file in the data folder pauses the local AI and frees the GPU.
    // Prices, waiting trades and news checking keep running. Survives restarts.
    let pause_file = cfg.platform.data_dir.join("AI_PAUSED");
    system.pipeline.set_ai_paused(pause_file.exists());
    let (tx, rx) = tokio::sync::watch::channel(false);
    {
        let pipeline = system.pipeline.clone();
        let ollama =
            matches!(cfg.reasoning.llm.provider, at_reason::LlmProvider::Ollama).then(|| {
                (
                    cfg.reasoning
                        .llm
                        .ollama_url
                        .trim_end_matches('/')
                        .to_string(),
                    cfg.reasoning.llm.ollama_model.clone(),
                )
            });
        let http = http.clone();
        let mut rx = rx.clone();
        tokio::spawn(async move {
            let mut unloaded = false;
            loop {
                tokio::select! {
                    _ = tokio::time::sleep(std::time::Duration::from_secs(3)) => {}
                    _ = rx.changed() => break,
                }
                let paused = pause_file.exists();
                pipeline.set_ai_paused(paused);
                if !paused {
                    unloaded = false;
                    continue;
                }
                // Free the GPU once no AI call is in flight (an unfinished one completes first).
                if !unloaded && !pipeline.is_busy() {
                    if let Some((url, model)) = &ollama {
                        let body = serde_json::json!({ "model": model, "keep_alive": 0 });
                        match http
                            .post_json(&format!("{url}/api/generate"), &[], &body)
                            .await
                        {
                            Ok(_) => {
                                tracing::info!(model = %model, "game mode: AI model unloaded, GPU is free")
                            }
                            Err(e) => {
                                tracing::warn!(error = %format!("{e:#}"), "game mode: could not ask Ollama to unload the model")
                            }
                        }
                    }
                    unloaded = true;
                }
            }
        });
    }
    let ops = tokio::spawn(at_platform::serve(system.pipeline.clone(), rx.clone()));

    let momentum_tasks = momentum.as_ref().map(|(trader, path)| {
        let history = {
            let trader = trader.clone();
            let http = http.clone();
            let dir = cfg.platform.data_dir.join("minute-history");
            let report = cfg.platform.data_dir.join("momentum-backtest.txt");
            let mut rx = rx.clone();
            tokio::spawn(async move {
                loop {
                    run_momentum_test(&trader, http.as_ref(), &dir, &report).await;
                    tokio::select! {
                        _ = tokio::time::sleep(std::time::Duration::from_secs(24 * 3600)) => {}
                        _ = rx.changed() => break,
                    }
                }
            })
        };
        let trading = {
            let trader = trader.clone();
            let pipeline = system.pipeline.clone();
            let path = path.clone();
            let mut rx = rx.clone();
            tokio::spawn(async move {
                let mut every = tokio::time::interval(std::time::Duration::from_secs(
                    trader.config().eval_secs,
                ));
                let mut n: u64 = 0;
                loop {
                    tokio::select! {
                        _ = every.tick() => {}
                        _ = rx.changed() => break,
                    }
                    trader.tick().await;
                    let equity = pipeline.portfolio().await.map_or(0.0, |s| s.equity);
                    pipeline.set_strategy_status(trader.status_json(equity));
                    n += 1;
                    if n.is_multiple_of(6) {
                        if let Err(e) = save_json(&trader.snapshot(), &path) {
                            tracing::warn!(error = %format!("{e:#}"), "could not save momentum.json");
                        }
                    }
                }
            })
        };
        (history, trading)
    });

    // Continuous map learning: restore what was learned, then every 10 minutes check stories
    // whose outcome is due against prices, update link strengths (at most once a day) and
    // swap in the updated map. Saved to map_learning.json.
    let learn_path = cfg.platform.data_dir.join("map_learning.json");
    if let Ok(text) = std::fs::read_to_string(&learn_path) {
        match serde_json::from_str(&text) {
            Ok(state) => {
                system.reasoner.restore_learning(state);
                tracing::info!(path = %learn_path.display(), "map learning restored");
            }
            Err(e) => {
                tracing::warn!(error = %e, "could not read map_learning.json; starting fresh")
            }
        }
    }
    // Dollar price history: the USDT/TRY rate every hour, the coin history once.
    let research_task = cfg.research.crypto_history.then(|| {
        let http = http.clone();
        let dir = cfg.platform.data_dir.clone();
        tokio::spawn(async move {
            let mut every = tokio::time::interval(std::time::Duration::from_secs(3600));
            loop {
                every.tick().await;
                let now = chrono::Utc::now().timestamp();
                if let Err(e) = at_app::research::update(http.as_ref(), &dir, now).await {
                    tracing::warn!(error = %format!("{e:#}"), "could not update the price history");
                }
            }
        })
    });
    let learner_task = {
        let reasoner = system.reasoner.clone();
        let pipeline = system.pipeline.clone();
        let path = learn_path.clone();
        let report_path = cfg.platform.data_dir.join("map-learning-report.txt");
        let mut rx = rx.clone();
        tokio::spawn(async move {
            let mut every = tokio::time::interval(std::time::Duration::from_secs(600));
            loop {
                tokio::select! {
                    _ = every.tick() => {}
                    _ = rx.changed() => break,
                }
                let report = reasoner.learn();
                let _ = std::fs::write(&report_path, &report);
                pipeline.set_learning_report(report);
                if let Err(e) = save_learning(&reasoner, &path) {
                    tracing::warn!(error = %format!("{e:#}"), "could not save map learning");
                }
            }
        })
    };

    let main_loop = tokio::spawn(system.pipeline.clone().run(rx.clone()));

    // Save learned source weights every 5 minutes and at shutdown.
    let saver = {
        let verifier = system.verifier.clone();
        let path = cred_path.clone();
        let mut rx = rx.clone();
        tokio::spawn(async move {
            let mut every = tokio::time::interval(std::time::Duration::from_secs(300));
            every.tick().await;
            loop {
                tokio::select! {
                    _ = every.tick() => {}
                    _ = rx.changed() => break,
                }
                if let Err(e) = save_weights(&verifier, &path) {
                    tracing::warn!(error = %format!("{e:#}"), "could not save learned source weights");
                }
            }
        })
    };

    // Refresh price history once a day and update the episode memory. (Pattern rule weights on
    // the map are recomputed at the next start.)
    if cfg.knowledge.enabled {
        let kcfg = cfg.knowledge.clone();
        let data_dir = cfg.platform.data_dir.clone();
        let http = http.clone();
        let reasoner = system.reasoner.clone();
        let mut rx = rx.clone();
        let every = std::time::Duration::from_secs(cfg.knowledge.refresh_hours.max(1) * 3600);
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = tokio::time::sleep(every) => {}
                    _ = rx.changed() => break,
                }
                let dir = at_app::knowledge::history_dir(&data_dir);
                at_app::knowledge::refresh_history(&kcfg, &http, &dir).await;
                match at_app::knowledge::build_knowledge(
                    &kcfg,
                    &data_dir,
                    chrono::Utc::now().date_naive(),
                ) {
                    Ok(k) => {
                        reasoner.set_memory(k.memory);
                        tracing::info!("episode memory refreshed");
                    }
                    Err(e) => {
                        tracing::warn!(error = %format!("{e:#}"), "could not refresh the episode memory")
                    }
                }
            }
        });
    }

    // Save the waiting trades every 30 seconds (and at shutdown, below).
    let pending_saver = {
        let executor = system.executor.clone();
        let path = pend_path.clone();
        let mut rx = rx.clone();
        tokio::spawn(async move {
            let mut every = tokio::time::interval(std::time::Duration::from_secs(30));
            loop {
                tokio::select! {
                    _ = every.tick() => {}
                    _ = rx.changed() => break,
                }
                if let Err(e) = at_app::save_pending(&executor, &path).await {
                    tracing::warn!(error = %format!("{e:#}"), "could not save waiting trades");
                }
            }
        })
    };

    // Stop on Ctrl+C, or when a RESTART file appears in the data folder (the Windows launcher's
    // update and resume scripts use it, so the engine saves everything before stopping).
    let restart_file = cfg.platform.data_dir.join("RESTART");
    let restart_requested = async {
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            if restart_file.exists() {
                let _ = std::fs::remove_file(&restart_file);
                return;
            }
        }
    };
    tokio::select! {
        r = tokio::signal::ctrl_c() => { r.context("waiting for Ctrl-C")?; tracing::info!("shutdown requested"); }
        _ = restart_requested => tracing::info!("restart requested"),
    }
    let _ = tx.send(true);
    main_loop.await.context("main loop task")??;
    ops.await.context("ops task")??;
    let _ = saver.await;
    let _ = pending_saver.await;
    if let Some((history, trading)) = momentum_tasks {
        history.abort();
        let _ = trading.await;
    }
    if let Some((trader, path)) = &momentum {
        save_json(&trader.snapshot(), path)?;
        tracing::info!(path = %path.display(), "saved the fast strategy's state");
    }
    if let Some(t) = research_task {
        t.abort();
    }
    let _ = learner_task.await;
    save_learning(&system.reasoner, &learn_path)?;
    tracing::info!(path = %learn_path.display(), "saved map learning");
    let waiting = at_app::save_pending(&system.executor, &pend_path).await?;
    tracing::info!(waiting, path = %pend_path.display(), "saved waiting trades");
    at_app::save_credibility(&system, &cred_path)?;
    tracing::info!(path = %cred_path.display(), "saved learned source weights");
    Ok(())
}

fn save_json<T: serde::Serialize>(value: &T, path: &Path) -> anyhow::Result<()> {
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_string(value)?)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

/// Download/refresh minute history for every coin, seed the live bars, run the history test and
/// set whether the strategy may open trades.
async fn run_momentum_test(
    trader: &at_platform::momentum_live::MomentumTrader,
    http: &dyn at_core::HttpClient,
    dir: &Path,
    report: &Path,
) {
    use at_platform::momentum as m;
    let cfg = trader.config().clone();
    let now = chrono::Utc::now();
    let mut data = std::collections::BTreeMap::new();
    let mut errors = Vec::new();
    for s in &cfg.symbols {
        match m::refresh_history(http, &cfg, s, dir, now).await {
            Ok(bars) if !bars.is_empty() => {
                let keep = bars.len().saturating_sub(cfg.warmup_bars() * 2);
                trader.seed_bars(&s.symbol, &bars[keep..]);
                tracing::info!(symbol = %s.symbol, minutes = bars.len(), "fast strategy: minute history ready");
                data.insert(s.symbol.clone(), bars);
            }
            Ok(_) => errors.push(format!("{}: no history returned", s.symbol)),
            Err(e) => errors.push(format!("{}: {e:#}", s.symbol)),
        }
    }
    for e in &errors {
        tracing::warn!(error = %e, "fast strategy: history download failed");
    }
    if data.is_empty() {
        let why = format!("history test could not run: {}", errors.join("; "));
        trader.set_gate_error(why.clone());
        let _ = std::fs::write(report, &why);
        return;
    }
    let summary = m::backtest(&data, &trader.live_half_spreads(), &cfg);
    trader.set_backtest(&summary, now);
    let mut text = summary.text.clone();
    if !errors.is_empty() {
        text.push_str(&format!(
            "\nNot tested (no history): {}\n",
            errors.join("; ")
        ));
    }
    let _ = std::fs::write(report, &text);
    tracing::info!(verdict = %summary.verdict, "fast strategy: history test");
}

fn save_learning(reasoner: &at_reason::engine::ReasoningEngine, path: &Path) -> anyhow::Result<()> {
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_string(&reasoner.learner().snapshot())?)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

fn save_weights(verifier: &at_verify::VerificationEngine, path: &Path) -> anyhow::Result<()> {
    let saved = verifier.export_credibility()?;
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_string_pretty(&saved)?)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

fn sources(path: &Path) -> anyhow::Result<()> {
    let cfg = AppConfig::load(path)?;
    let tmp = std::env::temp_dir().join(format!(
        "autotrader-sources-{}.sqlite",
        uuid::Uuid::new_v4()
    ));
    let clock: Arc<dyn Clock> = Arc::new(SimClock::new(SystemClock.now()));
    let built = build(&cfg, clock, default_http()?, Some(tmp.clone()));
    let _ = std::fs::remove_file(&tmp);
    let system = built?;
    let cred_path = at_app::credibility_path(&cfg);
    let restored = at_app::load_credibility(&system, &cred_path)?;
    println!(
        "learned weights: {} sources from {}",
        restored,
        cred_path.display()
    );
    println!("{:<34} {:>8} {:>8}  change", "source", "start", "learned");
    for (id, prior, learned) in system.verifier.source_report()? {
        let fmt = |v: Option<f64>| v.map_or("-".to_string(), |x| format!("{x:.3}"));
        let change = match (prior, learned) {
            (Some(p), Some(l)) if (l - p).abs() >= 0.0005 => format!("{:+.3}", l - p),
            (_, Some(_)) => "no change".into(),
            _ => "not seen yet".into(),
        };
        println!("{id:<34} {:>8} {:>8}  {change}", fmt(prior), fmt(learned));
    }
    println!("\n(start = configured weight; learned = current belief after confirmed, denied or market-judged events)");
    Ok(())
}

async fn run_replay(
    path: &Path,
    journal: Option<PathBuf>,
    report_path: Option<PathBuf>,
) -> anyhow::Result<()> {
    let cfg = AppConfig::load(path)?;
    let journal = journal.unwrap_or_else(|| {
        cfg.platform.data_dir.join(format!(
            "replay-{}.sqlite",
            SystemClock.now().format("%Y%m%dT%H%M%S")
        ))
    });
    let outcome = replay::run(&cfg, default_http()?, journal.clone()).await?;
    let r = &outcome.report;
    println!("replay {} -> {} ({} ticks)", r.from, r.to, r.ticks);
    println!("journal: {}", journal.display());
    println!("messages: {:?}", r.messages);
    println!(
        "decisions: {} approved, {} modified, {} rejected; {} fills",
        r.approved, r.modified, r.rejected, r.fills
    );
    println!(
        "equity: {:.2} -> {:.2} ({:+.2}%), max drawdown {:.2}%",
        r.start_equity,
        r.end_equity,
        r.total_return * 100.0,
        r.max_drawdown * 100.0
    );
    for (sym, pnl) in &r.pnl_by_symbol {
        println!("  pnl {sym:>10}: {pnl:>14.2}");
    }
    println!("alerts: {}", r.alerts.len());
    if let Some(p) = report_path {
        std::fs::write(&p, serde_json::to_string_pretty(r)?)
            .with_context(|| format!("writing {}", p.display()))?;
        println!("report written to {}", p.display());
    }
    Ok(())
}

async fn test_llm(path: &Path) -> anyhow::Result<()> {
    use at_reason::{build_llm, LlmRequest, LlmTier};
    let cfg = AppConfig::load(path)?;
    let http = at_app::wiring::llm_http(&cfg, &default_http()?)?;
    let llm = build_llm(&cfg.reasoning.llm, http)?;
    println!("provider: {:?}", cfg.reasoning.llm.provider);
    let started = std::time::Instant::now();
    let out = llm
        .complete_json(LlmRequest {
            tier: LlmTier::Fast,
            system: "You classify financial news. Answer only with the requested JSON.".into(),
            user: "Headline: \"TCMB politika faizini 250 baz puan artirdi\". Which direction does this push \
                   long-duration Turkish bond fund prices, and how confident are you (0 to 1)?"
                .into(),
            schema_name: "llm_check".into(),
            schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "direction": {"type": "string", "enum": ["up", "down", "unclear"]},
                    "confidence": {"type": "number"},
                    "reason": {"type": "string"}
                },
                "required": ["direction", "confidence", "reason"]
            }),
            max_tokens: 400,
        })
        .await
        .context("LLM test request failed")?;
    println!("model: {}", out.model);
    println!("answer: {}", serde_json::to_string_pretty(&out.json)?);
    println!("took: {:.1} s", started.elapsed().as_secs_f64());
    Ok(())
}

struct ConsolePrompt;

impl at_ingest::LoginPrompt for ConsolePrompt {
    fn ask(&self, question: &str, secret: bool) -> anyhow::Result<String> {
        use std::io::Write as _;
        if secret {
            return Ok(rpassword::prompt_password(question)?);
        }
        print!("{question}");
        std::io::stdout().flush()?;
        let mut line = String::new();
        std::io::stdin().read_line(&mut line)?;
        Ok(line)
    }
}

/// The `telegram_user` source of the config and its API id/hash from the environment.
fn telegram_setup(
    path: &Path,
) -> anyhow::Result<(at_ingest::config::TelegramUserConfig, i32, String)> {
    let cfg = AppConfig::load(path)?;
    let tg = cfg
        .ingest
        .sources
        .iter()
        .find_map(|s| match s {
            at_ingest::SourceConfig::TelegramUser(c) => Some(c.clone()),
            _ => None,
        })
        .ok_or_else(|| anyhow::anyhow!("{} has no telegram_user source", path.display()))?;
    let api_id = std::env::var(&tg.api_id_env)
        .ok()
        .and_then(|v| v.trim().parse::<i32>().ok())
        .ok_or_else(|| {
            anyhow::anyhow!(
                "set {} (the api_id number from my.telegram.org) first",
                tg.api_id_env
            )
        })?;
    let api_hash = std::env::var(&tg.api_hash_env)
        .ok()
        .filter(|v| !v.trim().is_empty())
        .ok_or_else(|| {
            anyhow::anyhow!(
                "set {} (the api_hash from my.telegram.org) first",
                tg.api_hash_env
            )
        })?;
    Ok((tg, api_id, api_hash))
}

async fn telegram_login(path: &Path) -> anyhow::Result<()> {
    let (tg, api_id, api_hash) = telegram_setup(path)?;
    println!(
        "Logging in to Telegram to read public channels. Your login stays on this computer in"
    );
    println!("  {}", tg.session_file.display());
    println!("Anyone with that file can use your Telegram account: keep it private.\n");
    let name = at_ingest::telegram_login(api_id, api_hash.trim(), &tg.session_file, &ConsolePrompt)
        .await?;
    println!(
        "\nLogged in as {name}. Restart the engine (update-now.bat) to start reading channels."
    );
    Ok(())
}

async fn telegram_logout(path: &Path) -> anyhow::Result<()> {
    let (tg, api_id, _) = telegram_setup(path)?;
    at_ingest::telegram_logout(api_id, &tg.session_file).await?;
    println!(
        "Logged out of Telegram and deleted {}.",
        tg.session_file.display()
    );
    Ok(())
}
