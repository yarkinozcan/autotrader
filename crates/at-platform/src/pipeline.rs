//! The pipeline: wires the five layers together through trait objects, journals every message,
//! isolates failures, and enforces the kill switch.
//!
//! Data flow for one raw item (see `docs/IMPLEMENTATION_PLAN.md`):
//! `RawItem -> Verifier -> EventUpdate -> (RiskGate.on_event_update | Reasoner -> Signal ->
//! RiskGate.evaluate) -> RiskDecision -> Executor.submit -> Order/Fill`.
//!
//! Fail-closed rules implemented here:
//! * a message is journaled **before** it is acted on; if the journal cannot be written the item
//!   is dropped, and after repeated failures the kill switch is engaged;
//! * every stage call is isolated (error, panic or timeout) - the pipeline alerts
//!   (rate-limited) and carries on with the next item;
//! * while the kill switch is active nothing is submitted and `Executor::on_tick` is not called;
//! * a `Rejected` decision never results in a submit, even if it carries intents.

use std::collections::{HashSet, VecDeque};
use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use chrono::Duration as ChronoDuration;
use futures_util::FutureExt;
use serde::Serialize;

use at_core::*;

use crate::config::PlatformConfig;
use crate::journal::Journal;
use crate::killswitch::KillSwitch;
use crate::metrics::Metrics;
use crate::notify::{build_notifiers, Admission, AlertDispatcher, AlertRateLimiter, Notifier};
use crate::supervisor::{panic_message, FailureSink};

/// Consecutive journal write failures after which the kill switch is engaged.
pub const JOURNAL_FAILURE_LIMIT: u32 = 3;

/// Everything the pipeline is built from. The app crate constructs the concrete layer objects.
pub struct PipelineParts {
    /// Layer 2.
    pub verifier: Arc<dyn Verifier>,
    /// Layer 3.
    pub reasoner: Arc<dyn Reasoner>,
    /// Layer 4.
    pub risk: Arc<dyn RiskGate>,
    /// Layer 5.
    pub executor: Arc<dyn Executor>,
    /// Layer 1 sources, polled in this order.
    pub sources: Vec<Arc<dyn Source>>,
    /// Layer 1 market feeds, polled in this order.
    pub feeds: Vec<Arc<dyn MarketFeed>>,
    /// Cache the feeds write into (shared with the layers' `MarketData` readers).
    pub market_data: Arc<InMemoryMarketData>,
    /// Time source (a [`SimClock`] in replays).
    pub clock: Arc<dyn Clock>,
    /// Audit journal.
    pub journal: Journal,
    /// Extra notifiers; those enabled in `PlatformConfig::notifiers` are added to these.
    pub notifiers: Vec<Arc<dyn Notifier>>,
    /// HTTP client used to build the configured Telegram / webhook notifiers.
    pub http: Arc<dyn HttpClient>,
}

/// Counters for one [`Pipeline::tick`] (or a sum of several).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct TickStats {
    /// Quotes/bars written by feeds.
    pub feed_updates: usize,
    /// Raw items processed.
    pub items: usize,
    /// Event updates produced by the verifier.
    pub event_updates: usize,
    /// Signals produced by the reasoner.
    pub signals: usize,
    /// Risk decisions journaled (including rejections).
    pub decisions: usize,
    /// Intents handed to the executor.
    pub intents_submitted: usize,
    /// Intents withheld because the kill switch was active.
    pub intents_blocked: usize,
    /// Order records journaled.
    pub orders: usize,
    /// Fills journaled.
    pub fills: usize,
    /// Isolated stage failures (errors, panics, timeouts).
    pub errors: usize,
}

impl TickStats {
    /// Add `other` into `self`.
    pub fn merge(&mut self, other: &TickStats) {
        self.feed_updates += other.feed_updates;
        self.items += other.items;
        self.event_updates += other.event_updates;
        self.signals += other.signals;
        self.decisions += other.decisions;
        self.intents_submitted += other.intents_submitted;
        self.intents_blocked += other.intents_blocked;
        self.orders += other.orders;
        self.fills += other.fills;
        self.errors += other.errors;
    }
}

/// Result of [`Pipeline::health`].
#[derive(Debug, Clone, Serialize)]
pub struct HealthStatus {
    /// True if the last tick is younger than three tick intervals.
    pub ok: bool,
    /// Time of the last completed tick, if any.
    pub last_tick_at: Option<Timestamp>,
    /// Seconds since the last tick (or since start-up if none yet).
    pub age_secs: i64,
    /// Seconds after which the pipeline is reported unhealthy.
    pub max_age_secs: i64,
    /// Whether the kill switch is active.
    pub kill_switch_active: bool,
    /// Risk gate mode.
    pub trading_mode: TradingMode,
    /// A news item is being processed right now (local AI calls can take a while).
    pub busy: bool,
    /// News items waiting to be processed.
    pub backlog: usize,
    /// The local AI is paused ("game mode"): news is still read and checked, prices and waiting
    /// trades keep running, but no new trade ideas are made until it resumes.
    pub ai_paused: bool,
    /// News stories held for the AI while it is paused.
    pub held_for_ai: usize,
}

struct SeenSet {
    set: HashSet<Id>,
    order: VecDeque<Id>,
    cap: usize,
}

impl SeenSet {
    fn new(cap: usize) -> Self {
        SeenSet {
            set: HashSet::new(),
            order: VecDeque::new(),
            cap,
        }
    }
    /// True if `id` was not present.
    fn insert(&mut self, id: Id) -> bool {
        if !self.set.insert(id) {
            return false;
        }
        self.order.push_back(id);
        if self.order.len() > self.cap {
            if let Some(old) = self.order.pop_front() {
                self.set.remove(&old);
            }
        }
        true
    }
}

struct State {
    started_at: Timestamp,
    last_tick_at: Option<Timestamp>,
    last_snapshot_journaled: Option<Timestamp>,
    latest_snapshot: Option<PortfolioSnapshot>,
    seen_fills: SeenSet,
}

/// The operations layer. Cheap to share: wrap in an `Arc` and hand to the live loop and ops API.
pub struct Pipeline {
    pub(crate) verifier: Arc<dyn Verifier>,
    pub(crate) reasoner: Arc<dyn Reasoner>,
    pub(crate) risk: Arc<dyn RiskGate>,
    pub(crate) executor: Arc<dyn Executor>,
    pub(crate) sources: Vec<Arc<dyn Source>>,
    pub(crate) feeds: Vec<Arc<dyn MarketFeed>>,
    pub(crate) market_data: Arc<InMemoryMarketData>,
    pub(crate) clock: Arc<dyn Clock>,
    pub(crate) journal: Journal,
    pub(crate) cfg: PlatformConfig,
    pub(crate) kill: KillSwitch,
    pub(crate) metrics: Arc<Metrics>,
    limiter: AlertRateLimiter,
    dispatcher: AlertDispatcher,
    tick_lock: tokio::sync::Mutex<()>,
    state: Mutex<State>,
    journal_failures: AtomicU32,
    stage_errors: AtomicU64,
    outcomes: Mutex<crate::outcomes::OutcomeTracker>,
    dashboard_assets: std::sync::OnceLock<Vec<crate::dashboard::AssetInfo>>,
    busy_since: Mutex<Option<Timestamp>>,
    backlog: std::sync::atomic::AtomicUsize,
    ai_paused: std::sync::atomic::AtomicBool,
    /// Latest update per event, held while the AI is paused.
    held: Mutex<Vec<(EventUpdate, Timestamp)>>,
    /// Ideas rejected only because the price was too old (e.g. a 15-minute-delayed market that
    /// just opened): (signal, when the news arrived, when it was parked). Re-checked as soon as a
    /// newer price arrives, for up to `PARK_MAX_MINUTES`.
    parked: Mutex<Vec<(Signal, Timestamp, Timestamp)>>,
    learning_report: Mutex<String>,
    strategy_status: Mutex<serde_json::Value>,
}

/// How long an idea waits for a fresh price before it is dropped.
const PARK_MAX_MINUTES: i64 = 30;

/// Held stories older than this when the AI resumes are dropped: the market has moved on.
const HELD_MAX_AGE_HOURS: i64 = 6;

fn mode_value(m: TradingMode) -> f64 {
    match m {
        TradingMode::Normal => 0.0,
        TradingMode::ReduceOnly => 1.0,
        TradingMode::Halted => 2.0,
    }
}

impl Pipeline {
    /// Build the pipeline. Validates `cfg`, creates `cfg.data_dir`, builds the notifiers enabled
    /// in the config (failing if a required environment variable is missing), and - if a `KILL`
    /// file is already present - puts the risk gate into `Halted` immediately.
    pub fn new(parts: PipelineParts, cfg: PlatformConfig) -> anyhow::Result<Self> {
        cfg.validate()?;
        std::fs::create_dir_all(&cfg.data_dir)
            .map_err(|e| anyhow::anyhow!("creating data_dir {}: {e}", cfg.data_dir.display()))?;
        let mut notifiers = parts.notifiers;
        notifiers.extend(build_notifiers(&cfg.notifiers, parts.http)?);
        let now = parts.clock.now();
        let metrics = Arc::new(Metrics::new());
        describe_metrics(&metrics);
        let kill = KillSwitch::new(&cfg.data_dir);
        let outcomes_cfg = cfg.outcomes.clone();
        let pipeline = Pipeline {
            verifier: parts.verifier,
            reasoner: parts.reasoner,
            risk: parts.risk,
            executor: parts.executor,
            sources: parts.sources,
            feeds: parts.feeds,
            market_data: parts.market_data,
            clock: parts.clock,
            journal: parts.journal,
            limiter: AlertRateLimiter::new(ChronoDuration::seconds(
                cfg.alert_rate_limit_secs as i64,
            )),
            dispatcher: AlertDispatcher::new(
                notifiers,
                Duration::from_secs(cfg.notify_timeout_secs),
            ),
            cfg,
            kill,
            metrics,
            tick_lock: tokio::sync::Mutex::new(()),
            state: Mutex::new(State {
                started_at: now,
                last_tick_at: None,
                last_snapshot_journaled: None,
                latest_snapshot: None,
                seen_fills: SeenSet::new(100_000),
            }),
            journal_failures: AtomicU32::new(0),
            stage_errors: AtomicU64::new(0),
            outcomes: Mutex::new(crate::outcomes::OutcomeTracker::new(outcomes_cfg)),
            dashboard_assets: std::sync::OnceLock::new(),
            busy_since: Mutex::new(None),
            backlog: std::sync::atomic::AtomicUsize::new(0),
            ai_paused: std::sync::atomic::AtomicBool::new(false),
            held: Mutex::new(Vec::new()),
            parked: Mutex::new(Vec::new()),
            learning_report: Mutex::new(String::new()),
            strategy_status: Mutex::new(serde_json::json!({ "enabled": false })),
        };
        if pipeline.kill.is_active() {
            pipeline.set_risk_mode(TradingMode::Halted, "KILL file present at start-up");
        }
        Ok(pipeline)
    }

    // ----- accessors -------------------------------------------------------------------

    /// Platform configuration.
    pub fn config(&self) -> &PlatformConfig {
        &self.cfg
    }
    /// The audit journal.
    pub fn journal(&self) -> &Journal {
        &self.journal
    }
    /// Metric registry.
    pub fn metrics(&self) -> &Arc<Metrics> {
        &self.metrics
    }
    /// The kill switch.
    pub fn kill_switch(&self) -> &KillSwitch {
        &self.kill
    }
    /// The injected clock.
    pub fn clock(&self) -> &Arc<dyn Clock> {
        &self.clock
    }
    /// Current risk gate mode.
    pub fn trading_mode(&self) -> TradingMode {
        self.risk.mode()
    }
    /// Portfolio snapshot taken by the most recent housekeeping pass.
    /// Names and classes of the tradeable assets, for the dashboard. Set once at start-up.
    pub fn set_dashboard_assets(&self, assets: Vec<crate::dashboard::AssetInfo>) {
        let _ = self.dashboard_assets.set(assets);
    }

    /// See [`Pipeline::set_dashboard_assets`]; empty if never set.
    pub fn dashboard_assets(&self) -> &[crate::dashboard::AssetInfo] {
        self.dashboard_assets.get().map_or(&[], Vec::as_slice)
    }

    /// Number of news items waiting to be processed (set by the live loop).
    pub fn set_backlog(&self, n: usize) {
        self.backlog.store(n, Ordering::SeqCst);
    }

    /// The live market data cache the feeds write to.
    pub fn market_data(&self) -> &InMemoryMarketData {
        &self.market_data
    }

    pub fn latest_snapshot(&self) -> Option<PortfolioSnapshot> {
        self.state
            .lock()
            .ok()
            .and_then(|s| s.latest_snapshot.clone())
    }

    /// Liveness: healthy while the last tick (or start-up, before the first tick) is younger than
    /// three tick intervals.
    pub fn health(&self) -> HealthStatus {
        let now = self.clock.now();
        let (started, last) = self
            .state
            .lock()
            .map(|s| (s.started_at, s.last_tick_at))
            .unwrap_or_else(|p| (p.into_inner().started_at, None));
        let age = (now - last.unwrap_or(started)).num_seconds();
        let max_age = 3 * self.cfg.tick_interval_secs as i64;
        let busy_since = self.busy_since.lock().map(|b| *b).unwrap_or(None);
        // Working on an item is healthy as long as it is within the time its stages may take
        // (verifier + reasoner calls, each capped by stage_timeout_secs).
        let busy_ok = busy_since.is_some_and(|b| {
            (now - b).num_seconds() < 3 * self.cfg.stage_timeout_secs as i64 + max_age
        });
        HealthStatus {
            ok: age < max_age || busy_ok,
            busy: busy_since.is_some(),
            backlog: self.backlog.load(Ordering::SeqCst),
            ai_paused: self.ai_paused(),
            held_for_ai: self.held.lock().map(|h| h.len()).unwrap_or(0),
            last_tick_at: last,
            age_secs: age,
            max_age_secs: max_age,
            kill_switch_active: self.kill.is_active(),
            trading_mode: self.risk.mode(),
        }
    }

    // ----- alerts ----------------------------------------------------------------------

    /// Journal, count and dispatch an alert. With `key`, repeats within the rate-limit window are
    /// suppressed (and counted into the next emitted alert).
    pub async fn raise(
        &self,
        severity: Severity,
        source: &str,
        message: impl Into<String>,
        related: Vec<Id>,
        key: Option<&str>,
    ) {
        let mut message = message.into();
        if let Some(k) = key {
            match self.limiter.admit(k, self.clock.now()) {
                Admission::Suppress => {
                    self.metrics.inc("at_alerts_suppressed_total", &[]);
                    return;
                }
                Admission::Emit { suppressed } if suppressed > 0 => {
                    message.push_str(&format!(" ({suppressed} similar alerts suppressed)"));
                }
                Admission::Emit { .. } => {}
            }
        }
        let mut alert = Alert::new(self.clock.now(), severity, source, message);
        alert.related_ids = related;
        self.emit_alert(alert).await;
    }

    /// Like [`Pipeline::raise`] for an alert created elsewhere (e.g. by the risk gate); its id and
    /// timestamp are preserved.
    async fn relay_alert(&self, alert: Alert, key: String) {
        if let Admission::Suppress = self.limiter.admit(&key, self.clock.now()) {
            self.metrics.inc("at_alerts_suppressed_total", &[]);
            return;
        }
        self.emit_alert(alert).await;
    }

    async fn emit_alert(&self, alert: Alert) {
        self.metrics.inc(
            "at_alerts_total",
            &[("severity", severity_label(alert.severity))],
        );
        if let Err(e) = self.journal.append(&PipelineMessage::Alert(alert.clone())) {
            // Do not recurse into `journal()`: that would alert about the alert.
            self.metrics.inc("at_journal_failures_total", &[]);
            tracing::error!(error = %format!("{e:#}"), "could not journal alert");
        }
        self.dispatcher.dispatch(&alert).await;
    }

    /// Journal an informational audit record without notifying anyone.
    async fn record_note(
        &self,
        severity: Severity,
        source: &str,
        message: String,
        related: Vec<Id>,
    ) {
        let mut alert = Alert::new(self.clock.now(), severity, source, message);
        alert.related_ids = related;
        if let Err(e) = self.journal.append(&PipelineMessage::Alert(alert)) {
            self.metrics.inc("at_journal_failures_total", &[]);
            tracing::error!(error = %format!("{e:#}"), "could not journal note");
        }
    }

    // ----- journaling ------------------------------------------------------------------

    /// Append to the journal. Returns false on failure; callers must not act on unjournaled data.
    async fn journal_msg(&self, msg: &PipelineMessage) -> bool {
        match self.journal.append(msg) {
            Ok(_) => {
                self.journal_failures.store(0, Ordering::SeqCst);
                self.metrics
                    .inc("at_journal_entries_total", &[("kind", msg.kind())]);
                true
            }
            Err(e) => {
                self.metrics.inc("at_journal_failures_total", &[]);
                let n = self.journal_failures.fetch_add(1, Ordering::SeqCst) + 1;
                tracing::error!(kind = msg.kind(), failures = n, error = %format!("{e:#}"), "journal append failed");
                self.raise(
                    Severity::Critical,
                    "platform.journal",
                    format!("journal write failed ({n} consecutive): {e:#}"),
                    vec![],
                    Some("journal_failure"),
                )
                .await;
                if n >= JOURNAL_FAILURE_LIMIT {
                    self.halt("journal unavailable: audit trail cannot be written")
                        .await;
                }
                false
            }
        }
    }

    // ----- stage isolation -------------------------------------------------------------

    /// `kind` ("error" / "panic" / "timeout") is part of the rate-limit key so that a panic is
    /// never hidden behind an earlier, milder alert for the same stage.
    async fn stage_failed(
        &self,
        stage: &str,
        related: &[Id],
        detail: String,
        severity: Severity,
        kind: &str,
    ) {
        self.stage_errors.fetch_add(1, Ordering::SeqCst);
        self.metrics
            .inc("at_stage_errors_total", &[("stage", stage)]);
        tracing::warn!(stage, error = %detail, "stage failed; continuing");
        self.raise(
            severity,
            &format!("platform.{stage}"),
            format!("{stage} failed: {detail}"),
            related.to_vec(),
            Some(&format!("stage:{stage}:{kind}")),
        )
        .await;
    }

    /// Run an async stage call with panic and timeout isolation. `None` means it failed and an
    /// alert was raised.
    pub(crate) async fn guard<T, F>(&self, stage: &str, related: &[Id], fut: F) -> Option<T>
    where
        F: Future<Output = anyhow::Result<T>>,
    {
        let limit = Duration::from_secs(self.cfg.stage_timeout_secs);
        match tokio::time::timeout(limit, AssertUnwindSafe(fut).catch_unwind()).await {
            Ok(Ok(Ok(v))) => Some(v),
            Ok(Ok(Err(e))) => {
                self.stage_failed(stage, related, format!("{e:#}"), Severity::Warning, "error")
                    .await;
                None
            }
            Ok(Err(p)) => {
                self.stage_failed(
                    stage,
                    related,
                    format!("panic: {}", panic_message(p)),
                    Severity::Critical,
                    "panic",
                )
                .await;
                None
            }
            Err(_) => {
                self.stage_failed(
                    stage,
                    related,
                    format!("timed out after {}s", limit.as_secs()),
                    Severity::Warning,
                    "timeout",
                )
                .await;
                None
            }
        }
    }

    /// Run a synchronous stage call with panic isolation.
    async fn guard_sync<T>(&self, stage: &str, related: &[Id], f: impl FnOnce() -> T) -> Option<T> {
        match std::panic::catch_unwind(AssertUnwindSafe(f)) {
            Ok(v) => Some(v),
            Err(p) => {
                self.stage_failed(
                    stage,
                    related,
                    format!("panic: {}", panic_message(p)),
                    Severity::Critical,
                    "panic",
                )
                .await;
                None
            }
        }
    }

    fn observe_latency(&self, stage: &str, since: Timestamp) {
        let secs = (self.clock.now() - since)
            .num_microseconds()
            .unwrap_or(0)
            .max(0) as f64
            / 1e6;
        self.metrics
            .observe("at_stage_latency_seconds", &[("stage", stage)], secs);
    }

    fn set_risk_mode(&self, mode: TradingMode, reason: &str) {
        let risk = self.risk.clone();
        let reason = reason.to_string();
        if let Err(p) = std::panic::catch_unwind(AssertUnwindSafe(|| risk.set_mode(mode, &reason)))
        {
            tracing::error!(panic = %panic_message(p), "risk.set_mode panicked");
        }
    }

    // ----- kill switch -----------------------------------------------------------------

    /// Engage the kill switch: latch it, write the `KILL` file, put the risk gate into `Halted`
    /// and raise a Critical alert. Returns true if this call activated it.
    pub async fn halt(&self, reason: &str) -> bool {
        let newly = self.kill.activate(reason, self.clock.now());
        self.refresh_kill_switch().await;
        newly
    }

    /// React to the kill switch having become active (including an operator creating the file).
    pub async fn refresh_kill_switch(&self) {
        if let Some(reason) = self.kill.take_announcement() {
            self.set_risk_mode(TradingMode::Halted, &format!("kill switch: {reason}"));
            self.raise(
                Severity::Critical,
                "platform.kill_switch",
                format!("kill switch active: {reason}"),
                vec![],
                None,
            )
            .await;
        }
        self.metrics.set_gauge(
            "at_kill_switch_active",
            &[],
            if self.kill.is_active() { 1.0 } else { 0.0 },
        );
    }

    // ----- tick ------------------------------------------------------------------------

    /// Run the whole data flow once: poll feeds, poll every source, process each item, then
    /// housekeeping (executor tick, snapshot, drawdown check). Ticks never overlap.
    pub async fn tick(&self) -> TickStats {
        let _serial = self.tick_lock.lock().await;
        let errors_before = self.stage_errors.load(Ordering::SeqCst);
        let mut st = TickStats::default();
        self.refresh_kill_switch().await;
        st.feed_updates = self.poll_feeds().await;
        for source in &self.sources {
            let items = self
                .guard(&format!("source:{}", source.id()), &[], source.poll())
                .await
                .unwrap_or_default();
            for item in items {
                self.ingest(item, &mut st).await;
            }
        }
        self.housekeeping(&mut st).await;
        self.mark_tick();
        st.errors = (self.stage_errors.load(Ordering::SeqCst) - errors_before) as usize;
        self.metrics.inc("at_ticks_total", &[]);
        st
    }

    pub(crate) fn mark_tick(&self) {
        let now = self.clock.now();
        if let Ok(mut s) = self.state.lock() {
            s.last_tick_at = Some(now);
        }
        self.metrics.set_gauge(
            "at_last_tick_timestamp_seconds",
            &[],
            now.timestamp() as f64,
        );
    }

    async fn poll_feeds(&self) -> usize {
        let mut n = 0;
        for feed in &self.feeds {
            if let Some(c) = self
                .guard(
                    &format!("feed:{}", feed.id()),
                    &[],
                    feed.poll(&self.market_data),
                )
                .await
            {
                n += c;
                self.metrics.add("at_feed_updates_total", &[], c as u64);
            }
        }
        n
    }

    /// Process one raw item through the whole chain (used by the live loop). Serialised with ticks.
    pub async fn process_item(&self, item: RawItem) -> TickStats {
        let _serial = self.tick_lock.lock().await;
        let errors_before = self.stage_errors.load(Ordering::SeqCst);
        let mut st = TickStats::default();
        if let Ok(mut b) = self.busy_since.lock() {
            *b = Some(self.clock.now());
        }
        self.ingest(item, &mut st).await;
        if let Ok(mut b) = self.busy_since.lock() {
            *b = None;
        }
        st.errors = (self.stage_errors.load(Ordering::SeqCst) - errors_before) as usize;
        st
    }

    /// Pause or resume the local AI ("game mode"). While paused, news is still read, checked and
    /// journaled, debunked stories are still unwound, and approved trades still execute; only the
    /// AI analysis is held. On resume, held stories younger than six hours are analysed.
    pub fn set_ai_paused(&self, paused: bool) {
        let was = self.ai_paused.swap(paused, Ordering::SeqCst);
        if was != paused {
            tracing::info!(
                paused,
                "local AI {}",
                if paused { "paused" } else { "resumed" }
            );
        }
    }

    /// Latest plain-text report of what the map learned (shown on the dashboard).
    pub fn set_learning_report(&self, text: String) {
        if let Ok(mut r) = self.learning_report.lock() {
            *r = text;
        }
    }

    /// Latest status of the fast breakout strategy (for the dashboard).
    pub fn set_strategy_status(&self, v: serde_json::Value) {
        if let Ok(mut s) = self.strategy_status.lock() {
            *s = v;
        }
    }

    pub fn strategy_status(&self) -> serde_json::Value {
        self.strategy_status
            .lock()
            .map(|s| s.clone())
            .unwrap_or_default()
    }

    pub fn learning_report(&self) -> String {
        self.learning_report
            .lock()
            .map(|r| r.clone())
            .unwrap_or_default()
    }

    pub fn ai_paused(&self) -> bool {
        self.ai_paused.load(Ordering::SeqCst)
    }

    /// True while a news item is being processed (an AI call may be in flight).
    pub fn is_busy(&self) -> bool {
        self.busy_since.lock().map(|b| b.is_some()).unwrap_or(false)
    }

    fn hold_for_ai(&self, update: EventUpdate, received_at: Timestamp) {
        if let Ok(mut h) = self.held.lock() {
            // Keep only the latest update per event.
            h.retain(|(u, _)| u.event.id != update.event.id);
            h.push((update, received_at));
        }
    }

    /// After the AI resumes: analyse the stories held while it was paused (newest state of each
    /// event, oldest first), dropping those older than six hours.
    async fn analyse_held(&self, st: &mut TickStats) {
        if self.ai_paused() {
            return;
        }
        let held = match self.held.lock() {
            Ok(mut h) if !h.is_empty() => std::mem::take(&mut *h),
            _ => return,
        };
        let now = self.clock.now();
        let (fresh, stale): (Vec<_>, Vec<_>) = held
            .into_iter()
            .partition(|(u, _)| now - u.at < ChronoDuration::hours(HELD_MAX_AGE_HOURS));
        tracing::info!(
            analysing = fresh.len(),
            dropped_as_old = stale.len(),
            "AI resumed: going through the news held while it was paused"
        );
        for (update, received_at) in fresh {
            if self.ai_paused() {
                // Paused again midway: hold the rest.
                self.hold_for_ai(update, received_at);
                continue;
            }
            if let Ok(mut b) = self.busy_since.lock() {
                *b = Some(self.clock.now());
            }
            self.reason_and_decide(&update, received_at, st).await;
            if let Ok(mut b) = self.busy_since.lock() {
                *b = None;
            }
        }
    }

    /// One housekeeping pass (used by the live loop): kill-switch check, executor tick, snapshot,
    /// drawdown check, then any news held while the AI was paused. Serialised with ticks.
    pub async fn housekeeping_cycle(&self) -> TickStats {
        let _serial = self.tick_lock.lock().await;
        let errors_before = self.stage_errors.load(Ordering::SeqCst);
        let mut st = TickStats::default();
        self.refresh_kill_switch().await;
        self.housekeeping(&mut st).await;
        self.analyse_held(&mut st).await;
        self.recheck_parked(&mut st).await;
        self.mark_tick();
        st.errors = (self.stage_errors.load(Ordering::SeqCst) - errors_before) as usize;
        self.metrics.inc("at_ticks_total", &[]);
        st
    }

    async fn ingest(&self, item: RawItem, st: &mut TickStats) {
        st.items += 1;
        self.metrics.inc("at_items_total", &[]);
        let item_id = item.id;
        let received_at = item.received_at;
        // No audit record, no processing.
        if !self
            .journal_msg(&PipelineMessage::RawItem(item.clone()))
            .await
        {
            return;
        }
        let Some(Some(update)) = self
            .guard("verifier", &[item_id], self.verifier.process(item))
            .await
        else {
            return;
        };
        st.event_updates += 1;
        self.metrics.inc("at_event_updates_total", &[]);
        if !self
            .journal_msg(&PipelineMessage::EventUpdate(update.clone()))
            .await
        {
            return;
        }
        if let Ok(mut o) = self.outcomes.lock() {
            o.on_update(&update);
        }

        // Event-level risk handling (e.g. unwinding a debunked rumor).
        if let Some(snapshot) = self.fresh_snapshot(&[update.id]).await {
            let decision = self
                .guard_sync("risk.on_event_update", &[update.id], || {
                    self.risk.on_event_update(&update, &snapshot)
                })
                .await
                .flatten();
            if let Some(d) = decision {
                self.observe_latency("decision", received_at);
                self.handle_decision(d, Some(received_at), st).await;
            }
        }

        if self.ai_paused() {
            self.hold_for_ai(update, received_at);
            return;
        }
        self.reason_and_decide(&update, received_at, st).await;
    }

    /// Layer 3 onwards: the AI's analysis of an update, then risk checks and execution.
    async fn reason_and_decide(
        &self,
        update: &EventUpdate,
        received_at: Timestamp,
        st: &mut TickStats,
    ) {
        let signals = self
            .guard("reasoner", &[update.id], self.reasoner.analyze(update))
            .await
            .unwrap_or_default();
        for signal in signals {
            st.signals += 1;
            self.metrics.inc("at_signals_total", &[]);
            if !self
                .journal_msg(&PipelineMessage::Signal(signal.clone()))
                .await
            {
                continue;
            }
            let reference = self.market_data.quote(&signal.symbol).map(|q| q.mid());
            if let Ok(mut o) = self.outcomes.lock() {
                o.on_signal(&signal, reference);
            }
            self.observe_latency("signal", received_at);
            // Fresh snapshot per signal: an earlier fill in this loop changes cash and positions.
            let Some(snapshot) = self.fresh_snapshot(&[signal.id]).await else {
                continue;
            };
            let Some(decision) = self
                .guard_sync("risk.evaluate", &[signal.id], || {
                    self.risk.evaluate(&signal, &snapshot)
                })
                .await
            else {
                continue;
            };
            self.observe_latency("decision", received_at);
            let waits_for_price = stale_quote_only(&decision);
            self.handle_decision(decision, Some(received_at), st).await;
            if waits_for_price {
                self.park(signal, received_at);
            }
        }
    }

    fn park(&self, signal: Signal, received_at: Timestamp) {
        tracing::info!(
            symbol = %signal.symbol,
            "idea waits for a fresh price (up to {PARK_MAX_MINUTES} min) instead of being dropped"
        );
        if let Ok(mut p) = self.parked.lock() {
            p.retain(|(s, _, _)| s.id != signal.id);
            p.push((signal, received_at, self.clock.now()));
        }
    }

    /// Ideas parked for an old price: re-check those whose price has been updated since; drop
    /// those that waited too long.
    async fn recheck_parked(&self, st: &mut TickStats) {
        let now = self.clock.now();
        let due: Vec<(Signal, Timestamp, Timestamp)> = match self.parked.lock() {
            Ok(mut p) if !p.is_empty() => {
                let mut due = Vec::new();
                let mut keep = Vec::new();
                for entry in p.drain(..) {
                    let (sig, _, parked_at) = &entry;
                    let fresh = self
                        .market_data
                        .quote(&sig.symbol)
                        .is_some_and(|q| q.at > *parked_at);
                    if fresh {
                        due.push(entry);
                    } else if now - *parked_at < ChronoDuration::minutes(PARK_MAX_MINUTES) {
                        keep.push(entry);
                    } else {
                        tracing::info!(symbol = %sig.symbol, "no fresh price within {PARK_MAX_MINUTES} min; idea dropped");
                    }
                }
                *p = keep;
                due
            }
            _ => return,
        };
        for (signal, received_at, _) in due {
            let Some(snapshot) = self.fresh_snapshot(&[signal.id]).await else {
                continue;
            };
            let Some(decision) = self
                .guard_sync("risk.evaluate", &[signal.id], || {
                    self.risk.evaluate(&signal, &snapshot)
                })
                .await
            else {
                continue;
            };
            tracing::info!(symbol = %signal.symbol, verdict = ?decision.verdict, "re-checked an idea with a fresh price");
            self.handle_decision(decision, Some(received_at), st).await;
        }
    }

    async fn fresh_snapshot(&self, related: &[Id]) -> Option<PortfolioSnapshot> {
        self.guard("executor.snapshot", related, async {
            Ok(self.executor.snapshot().await)
        })
        .await
    }

    async fn handle_decision(
        &self,
        decision: RiskDecision,
        origin: Option<Timestamp>,
        st: &mut TickStats,
    ) {
        st.decisions += 1;
        let verdict = match decision.verdict {
            Verdict::Approved => "approved",
            Verdict::Modified => "modified",
            Verdict::Rejected => "rejected",
        };
        self.metrics
            .inc("at_decisions_total", &[("verdict", verdict)]);
        // The decision is on record before any intent can reach a broker.
        if !self
            .journal_msg(&PipelineMessage::RiskDecision(decision.clone()))
            .await
        {
            return;
        }
        if decision.verdict == Verdict::Rejected {
            if !decision.intents.is_empty() {
                self.raise(
                    Severity::Warning,
                    "platform.risk",
                    "risk gate rejected a decision but attached intents; none submitted",
                    vec![decision.id],
                    Some("risk:rejected_with_intents"),
                )
                .await;
            }
            return;
        }
        for intent in decision.intents.iter().cloned() {
            if self.kill.is_active() {
                self.refresh_kill_switch().await;
                st.intents_blocked += 1;
                self.metrics
                    .inc("at_intents_total", &[("outcome", "blocked_kill_switch")]);
                self.record_note(
                    Severity::Warning,
                    "platform.kill_switch",
                    format!(
                        "intent {} ({:?} {} x{}) not submitted: kill switch active",
                        intent.id, intent.side, intent.symbol, intent.quantity
                    ),
                    vec![intent.id, decision.id],
                )
                .await;
                continue;
            }
            let ids = [intent.id, decision.id];
            st.intents_submitted += 1;
            match self
                .guard("executor.submit", &ids, self.executor.submit(intent))
                .await
            {
                Some(report) => {
                    self.metrics
                        .inc("at_intents_total", &[("outcome", "submitted")]);
                    self.record_report(report, origin, st).await;
                }
                None => self
                    .metrics
                    .inc("at_intents_total", &[("outcome", "submit_failed")]),
            }
        }
    }

    /// Current portfolio, as the executor reports it.
    pub async fn portfolio(&self) -> Option<PortfolioSnapshot> {
        self.fresh_snapshot(&[]).await
    }

    /// Orders from a rule-based strategy (e.g. the fast breakout strategy), which sizes its own
    /// trades within its own budget. The order is journaled as an approved decision carrying the
    /// strategy's reason, refused while trading is stopped, then executed and journaled like any
    /// other order. Returns the execution report (None if refused or the broker call failed).
    pub async fn submit_strategy_order(
        &self,
        strategy: &str,
        reason: String,
        intent: OrderIntent,
    ) -> Option<ExecutionReport> {
        let _serial = self.tick_lock.lock().await;
        self.refresh_kill_switch().await;
        if self.kill.is_active() {
            tracing::info!(strategy, symbol = %intent.symbol, "strategy order not sent: trading is stopped");
            return None;
        }
        let decision = RiskDecision {
            id: intent.decision_id,
            signal_id: None,
            event_id: None,
            at: self.clock.now(),
            verdict: Verdict::Approved,
            reasons: vec![format!("{strategy}: {reason}")],
            checks: vec![CheckResult {
                name: "strategy".into(),
                passed: true,
                detail: format!("{strategy} sized this order within its own budget"),
            }],
            intents: vec![intent.clone()],
        };
        if !self
            .journal_msg(&PipelineMessage::RiskDecision(decision))
            .await
        {
            return None;
        }
        let ids = [intent.id, intent.decision_id];
        let report = self
            .guard("executor.submit", &ids, self.executor.submit(intent))
            .await?;
        let mut st = TickStats::default();
        self.record_report(report.clone(), None, &mut st).await;
        Some(report)
    }

    /// Put trades that were still waiting when the engine last stopped back into execution,
    /// through the normal path (so fills are journaled). Sales go first, so a rotation buy finds
    /// its sale again. Expired trades are dropped; nothing is resubmitted while trading is stopped.
    /// Returns (resubmitted, dropped).
    pub async fn carry_over(&self, pending: Vec<PendingIntent>) -> (usize, usize) {
        if pending.is_empty() {
            return (0, 0);
        }
        if self.kill.is_active() {
            self.record_note(
                Severity::Warning,
                "platform.carry_over",
                format!(
                    "{} waiting trade(s) from before the restart were dropped: trading is stopped",
                    pending.len()
                ),
                pending.iter().map(|p| p.intent.id).collect(),
            )
            .await;
            return (0, pending.len());
        }
        let now = self.clock.now();
        let order = |p: &PendingIntent| match (p.intent.kind, p.stage) {
            (IntentKind::Reduce | IntentKind::Unwind, _) => 0,
            (IntentKind::Rotate, PendingStage::WaitingForSale) => 2,
            _ => 1,
        };
        let mut pending = pending;
        pending.sort_by_key(|p| (order(p), p.intent.created_at));
        let (mut resubmitted, mut dropped) = (0, 0);
        let mut st = TickStats::default();
        for p in pending {
            let mut intent = p.intent;
            if intent.expires_at <= now {
                dropped += 1;
                self.record_note(
                    Severity::Info,
                    "platform.carry_over",
                    format!(
                        "waiting {:?} {} x{} expired while the engine was stopped",
                        intent.side, intent.symbol, intent.quantity
                    ),
                    vec![intent.id, intent.decision_id],
                )
                .await;
                continue;
            }
            // A rotation buy whose sale already finished was resized to what the sale raised;
            // it is now a plain buy (its sale is not coming back).
            if intent.kind == IntentKind::Rotate && p.stage != PendingStage::WaitingForSale {
                intent.kind = IntentKind::Increase;
            }
            let ids = [intent.id, intent.decision_id];
            let label = format!("{:?} {} x{}", intent.side, intent.symbol, intent.quantity);
            match self
                .guard("executor.submit", &ids, self.executor.submit(intent))
                .await
            {
                Some(report) => {
                    resubmitted += 1;
                    self.record_note(
                        Severity::Info,
                        "platform.carry_over",
                        format!("waiting trade carried over the restart: {label}"),
                        ids.to_vec(),
                    )
                    .await;
                    self.record_report(report, None, &mut st).await;
                }
                None => dropped += 1,
            }
        }
        (resubmitted, dropped)
    }

    /// Trades accepted but not finished (see [`Executor::pending`]).
    pub async fn pending(&self) -> Vec<PendingIntent> {
        self.executor.pending().await
    }

    async fn record_report(
        &self,
        report: ExecutionReport,
        origin: Option<Timestamp>,
        st: &mut TickStats,
    ) {
        for order in &report.orders {
            if self
                .journal_msg(&PipelineMessage::Order(order.clone()))
                .await
            {
                st.orders += 1;
                self.metrics.inc(
                    "at_orders_total",
                    &[("status", order_status_label(order.status))],
                );
            }
        }
        for fill in &report.fills {
            let fresh = self
                .state
                .lock()
                .map(|mut s| s.seen_fills.insert(fill.id))
                .unwrap_or(true);
            if !fresh {
                continue;
            }
            if self.journal_msg(&PipelineMessage::Fill(fill.clone())).await {
                st.fills += 1;
                self.metrics.inc("at_fills_total", &[]);
                if let Some(t) = origin {
                    self.observe_latency("fill", t);
                }
            }
        }
        let related = vec![report.intent_id];
        match report.status {
            ExecStatus::Failed => {
                self.raise(
                    Severity::Critical,
                    "platform.execution",
                    format!("execution failed: {}", report.detail),
                    related,
                    Some("exec:failed"),
                )
                .await;
            }
            ExecStatus::Rejected => {
                self.raise(
                    Severity::Warning,
                    "platform.execution",
                    format!("execution rejected: {}", report.detail),
                    related,
                    Some("exec:rejected"),
                )
                .await;
            }
            status => {
                if report.orders.is_empty() && report.fills.is_empty() {
                    self.record_note(
                        Severity::Info,
                        "platform.execution",
                        format!("intent {status:?}: {}", report.detail),
                        related,
                    )
                    .await;
                }
            }
        }
    }

    /// Feed resolved events back to the verifier so source credibility learns, and journal each
    /// verdict as an Info alert linked to the event.
    async fn learn_from_outcomes(&self) {
        let now = self.clock.now();
        let md = self.market_data.clone();
        let resolutions = match self.outcomes.lock() {
            Ok(mut o) => o.evaluate(now, |sym| md.quote(sym).map(|q| q.mid())),
            Err(_) => return,
        };
        for r in resolutions {
            let recorded = self
                .guard(
                    "verifier.record_outcome",
                    &[r.event_id],
                    self.verifier.record_outcome(r.event_id, r.accurate),
                )
                .await
                .is_some();
            if recorded {
                self.metrics.inc("at_outcomes_total", &[]);
                self.raise(
                    Severity::Info,
                    "platform.outcomes",
                    format!(
                        "source learning: event judged {} ({})",
                        if r.accurate { "accurate" } else { "inaccurate" },
                        r.reason
                    ),
                    vec![r.event_id],
                    None,
                )
                .await;
            }
        }
    }

    pub(crate) async fn housekeeping(&self, st: &mut TickStats) {
        // Resting scheduled intents, TWAP slices and pending fund orders are held while halted.
        if self.kill.is_active() {
            if self.risk.mode() != TradingMode::Halted {
                self.set_risk_mode(TradingMode::Halted, "kill switch re-asserted");
            }
        } else if let Some(reports) = self
            .guard("executor.on_tick", &[], self.executor.on_tick())
            .await
        {
            for r in reports {
                self.record_report(r, None, st).await;
            }
        }

        self.learn_from_outcomes().await;

        let Some(snapshot) = self.fresh_snapshot(&[]).await else {
            return;
        };
        self.metrics.set_gauge("at_equity", &[], snapshot.equity);
        self.metrics.set_gauge("at_cash", &[], snapshot.cash);
        self.metrics
            .set_gauge("at_open_orders", &[], f64::from(snapshot.open_orders));
        self.metrics
            .set_gauge("at_trading_mode", &[], mode_value(self.risk.mode()));

        let due = {
            let Ok(mut s) = self.state.lock() else { return };
            s.latest_snapshot = Some(snapshot.clone());
            let due = s.last_snapshot_journaled.is_none_or(|t| {
                snapshot.at - t >= ChronoDuration::seconds(self.cfg.snapshot_secs as i64)
                    || snapshot.at < t
            });
            if due {
                s.last_snapshot_journaled = Some(snapshot.at);
            }
            due
        };
        if due {
            self.journal_msg(&PipelineMessage::Snapshot(snapshot.clone()))
                .await;
        }
        let alerts = self
            .guard_sync("risk.on_snapshot", &[], || self.risk.on_snapshot(&snapshot))
            .await
            .unwrap_or_default();
        for alert in alerts {
            let key = format!("risk:{}", alert.source);
            self.relay_alert(alert, key).await;
        }
    }

    /// Reconcile the executor ledger against the broker. A mismatch raises a Critical alert and
    /// moves the risk gate to `ReduceOnly` (unless it is already halted).
    pub async fn reconcile(&self) {
        let Some(report) = self
            .guard("executor.reconcile", &[], self.executor.reconcile())
            .await
        else {
            return;
        };
        if report.ok {
            self.metrics.inc("at_reconcile_total", &[("result", "ok")]);
            return;
        }
        self.metrics
            .inc("at_reconcile_total", &[("result", "mismatch")]);
        let symbols: Vec<&str> = report
            .mismatches
            .iter()
            .map(|m| m.symbol.as_str())
            .collect();
        self.raise(
            Severity::Critical,
            "platform.reconcile",
            format!(
                "ledger/broker mismatch ({} position(s): {}): {}",
                symbols.len(),
                symbols.join(","),
                report.detail
            ),
            vec![],
            Some("reconcile_mismatch"),
        )
        .await;
        if self.risk.mode() == TradingMode::Normal {
            self.set_risk_mode(TradingMode::ReduceOnly, "reconcile mismatch");
        }
    }
}

#[async_trait]
impl FailureSink for Pipeline {
    async fn task_failed(&self, task: &str, consecutive: u32, error: &str, alert: bool) {
        self.metrics
            .inc("at_task_restarts_total", &[("task", task)]);
        if alert {
            self.raise(
                Severity::Warning,
                "platform.supervisor",
                format!("task {task} failed {consecutive} times in a row: {error}"),
                vec![],
                Some(&format!("supervisor:{task}")),
            )
            .await;
        }
    }
}

fn severity_label(s: Severity) -> &'static str {
    match s {
        Severity::Info => "info",
        Severity::Warning => "warning",
        Severity::Critical => "critical",
    }
}

fn order_status_label(s: OrderStatus) -> &'static str {
    match s {
        OrderStatus::New => "new",
        OrderStatus::Submitted => "submitted",
        OrderStatus::PartiallyFilled => "partially_filled",
        OrderStatus::Filled => "filled",
        OrderStatus::Cancelled => "cancelled",
        OrderStatus::Rejected => "rejected",
        OrderStatus::Expired => "expired",
    }
}

fn describe_metrics(m: &Metrics) {
    for (name, help) in [
        ("at_ticks_total", "Pipeline ticks completed."),
        ("at_items_total", "Raw items processed."),
        (
            "at_event_updates_total",
            "Event updates produced by the verifier.",
        ),
        ("at_signals_total", "Signals produced by the reasoner."),
        ("at_decisions_total", "Risk decisions by verdict."),
        ("at_intents_total", "Order intents by outcome."),
        ("at_orders_total", "Order records journaled by status."),
        ("at_fills_total", "Fills journaled."),
        (
            "at_feed_updates_total",
            "Market data updates written by feeds.",
        ),
        ("at_stage_errors_total", "Isolated stage failures by stage."),
        ("at_alerts_total", "Alerts raised by severity."),
        (
            "at_alerts_suppressed_total",
            "Alerts dropped by the rate limiter.",
        ),
        (
            "at_journal_entries_total",
            "Journal entries appended by kind.",
        ),
        ("at_journal_failures_total", "Failed journal writes."),
        ("at_task_restarts_total", "Supervised task restarts."),
        ("at_reconcile_total", "Reconciliation runs by result."),
        (
            "at_stage_latency_seconds",
            "Latency from raw item receipt to signal / decision / fill.",
        ),
        ("at_equity", "Portfolio equity in base currency."),
        ("at_cash", "Cash in base currency."),
        ("at_open_orders", "Open orders."),
        (
            "at_trading_mode",
            "Risk gate mode: 0 normal, 1 reduce-only, 2 halted.",
        ),
        ("at_kill_switch_active", "1 if the kill switch is active."),
        (
            "at_last_tick_timestamp_seconds",
            "Unix time of the last completed tick.",
        ),
    ] {
        m.describe(name, help);
    }
}

/// The decision failed only because the price was too old (the quote check is the failing one
/// and it reports an age). Such an idea can wait for a fresh price.
fn stale_quote_only(d: &RiskDecision) -> bool {
    d.verdict == Verdict::Rejected
        && d.checks.iter().filter(|c| !c.passed).count() == 1
        && d.checks
            .iter()
            .any(|c| !c.passed && c.name == "quote" && c.detail.contains("s old, limit"))
}
