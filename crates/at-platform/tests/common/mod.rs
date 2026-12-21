//! Stub layer implementations and a harness shared by the integration tests.
#![allow(dead_code)]

use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use chrono::Duration as ChronoDuration;

use at_core::testkit::{raw_item, t0};
use at_core::*;
use at_platform::{Journal, Pipeline, PipelineParts, PlatformConfig};

// ---------------------------------------------------------------------------------------------
// Verifier: behaviour keyed on the item title.
//   "VERIFIER_ERR" -> Err, "VERIFIER_PANIC" -> panic, "NOISE" -> Ok(None), "DEBUNK ..." -> Debunked,
//   anything else -> Confirmed event update.
// ---------------------------------------------------------------------------------------------
#[derive(Default)]
pub struct StubVerifier {
    pub calls: AtomicUsize,
}

#[async_trait]
impl Verifier for StubVerifier {
    async fn process(&self, item: RawItem) -> anyhow::Result<Option<EventUpdate>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if item.title.starts_with("VERIFIER_ERR") {
            anyhow::bail!("verifier exploded on {}", item.title);
        }
        if item.title.starts_with("VERIFIER_SLOW") {
            // Stands in for a slow local-AI call.
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        }
        if item.title.starts_with("VERIFIER_PANIC") {
            panic!("verifier panicked");
        }
        if item.title.starts_with("NOISE") {
            return Ok(None);
        }
        let state = if item.title.starts_with("DEBUNK") {
            EventState::Debunked
        } else {
            EventState::Confirmed
        };
        let mut event = at_core::testkit::sample_event(state, item.received_at);
        event.title = item.title.clone();
        event.item_ids = vec![item.id];
        Ok(Some(EventUpdate {
            id: new_id(),
            at: item.received_at,
            event,
            change: EventChange::New,
            trigger_item: item,
        }))
    }

    async fn record_outcome(&self, _: Id, _: bool) -> anyhow::Result<()> {
        Ok(())
    }
}

/// One bullish BTCTRY signal per update, except "REASONER_ERR" (Err) and Debunked (none).
#[derive(Default)]
pub struct StubReasoner;

#[async_trait]
impl Reasoner for StubReasoner {
    async fn analyze(&self, update: &EventUpdate) -> anyhow::Result<Vec<Signal>> {
        if update.event.title.starts_with("REASONER_ERR") {
            anyhow::bail!("llm unavailable");
        }
        if update.event.state == EventState::Debunked {
            return Ok(vec![]);
        }
        let symbol = if update.event.title.contains("EXEC_ERR") {
            "FAILEXEC"
        } else if update.event.title.contains("EXEC_PANIC") {
            "PANICEXEC"
        } else if update.event.title.contains("EXEC_REJECT") {
            "REJECTEXEC"
        } else if update.event.title.contains("EXEC_SCHEDULE") {
            "SCHEDEXEC"
        } else if update.event.title.contains("RISK_REJECT") {
            "REJECTME"
        } else {
            "BTCTRY"
        };
        let mut s = at_core::testkit::sample_signal(
            symbol,
            Direction::Bullish,
            update.event.state,
            0.8,
            update.at,
        );
        s.event_id = update.event.id;
        Ok(vec![s])
    }
}

/// Deterministic risk gate. Approves a Buy of 10 units per signal unless halted or the symbol is
/// "REJECTME". `ignore_mode` makes it approve even while halted, to prove the platform itself
/// refuses to submit.
pub struct StubRisk {
    pub mode: Mutex<TradingMode>,
    pub mode_history: Mutex<Vec<(TradingMode, String)>>,
    pub ignore_mode: AtomicBool,
    pub snapshot_alerts: Mutex<Vec<Alert>>,
    pub rejected_with_intents: AtomicBool,
    pub evaluations: AtomicUsize,
    /// Reject every signal as "quote too old" (the quote check fails).
    pub stale_quote: AtomicBool,
}

impl Default for StubRisk {
    fn default() -> Self {
        StubRisk {
            mode: Mutex::new(TradingMode::Normal),
            mode_history: Mutex::new(vec![]),
            ignore_mode: AtomicBool::new(false),
            snapshot_alerts: Mutex::new(vec![]),
            rejected_with_intents: AtomicBool::new(false),
            evaluations: AtomicUsize::new(0),
            stale_quote: AtomicBool::new(false),
        }
    }
}

fn intent(
    decision_id: Id,
    signal: Option<&Signal>,
    event_id: Option<Id>,
    symbol: &str,
    side: Side,
    kind: IntentKind,
    at: Timestamp,
) -> OrderIntent {
    OrderIntent {
        id: new_id(),
        decision_id,
        signal_id: signal.map(|s| s.id),
        event_id,
        created_at: at,
        symbol: symbol.into(),
        side,
        quantity: 10.0,
        kind,
        urgency: Urgency::Normal,
        reference_price: 100.0,
        limit_price: None,
        not_before: None,
        expires_at: at + ChronoDuration::hours(1),
    }
}

impl RiskGate for StubRisk {
    fn evaluate(&self, signal: &Signal, _: &PortfolioSnapshot) -> RiskDecision {
        self.evaluations.fetch_add(1, Ordering::SeqCst);
        let id = new_id();
        if self.stale_quote.load(Ordering::SeqCst) {
            return RiskDecision {
                id,
                signal_id: Some(signal.id),
                event_id: Some(signal.event_id),
                at: signal.created_at,
                verdict: Verdict::Rejected,
                reasons: vec![format!(
                    "quote: {}: quote is 9999s old, limit 1800s (venue open)",
                    signal.symbol
                )],
                checks: vec![
                    CheckResult {
                        name: "mode".into(),
                        passed: true,
                        detail: "ok".into(),
                    },
                    CheckResult {
                        name: "quote".into(),
                        passed: false,
                        detail: format!(
                            "{}: quote is 9999s old, limit 1800s (venue open)",
                            signal.symbol
                        ),
                    },
                ],
                intents: vec![],
            };
        }
        let halted = *self.mode.lock().unwrap() == TradingMode::Halted
            && !self.ignore_mode.load(Ordering::SeqCst);
        let reject = halted || signal.symbol == "REJECTME";
        let intents = if reject && !self.rejected_with_intents.load(Ordering::SeqCst) {
            vec![]
        } else {
            vec![intent(
                id,
                Some(signal),
                Some(signal.event_id),
                &signal.symbol,
                Side::Buy,
                IntentKind::Increase,
                signal.created_at,
            )]
        };
        RiskDecision {
            id,
            signal_id: Some(signal.id),
            event_id: Some(signal.event_id),
            at: signal.created_at,
            verdict: if reject {
                Verdict::Rejected
            } else {
                Verdict::Approved
            },
            reasons: if reject {
                vec!["stub reject".into()]
            } else {
                vec![]
            },
            checks: vec![],
            intents,
        }
    }

    fn on_event_update(&self, update: &EventUpdate, _: &PortfolioSnapshot) -> Option<RiskDecision> {
        if update.event.state != EventState::Debunked {
            return None;
        }
        let id = new_id();
        Some(RiskDecision {
            id,
            signal_id: None,
            event_id: Some(update.event.id),
            at: update.at,
            verdict: Verdict::Approved,
            reasons: vec!["debunked: unwind".into()],
            checks: vec![],
            intents: vec![intent(
                id,
                None,
                Some(update.event.id),
                "BTCTRY",
                Side::Sell,
                IntentKind::Unwind,
                update.at,
            )],
        })
    }

    fn on_snapshot(&self, _: &PortfolioSnapshot) -> Vec<Alert> {
        self.snapshot_alerts.lock().unwrap().clone()
    }

    fn mode(&self) -> TradingMode {
        *self.mode.lock().unwrap()
    }

    fn set_mode(&self, mode: TradingMode, reason: &str) {
        *self.mode.lock().unwrap() = mode;
        self.mode_history
            .lock()
            .unwrap()
            .push((mode, reason.to_string()));
    }
}

/// Paper-ish executor with a tiny ledger (base currency only, no fees).
pub struct StubExecutor {
    pub md: Arc<InMemoryMarketData>,
    pub clock: Arc<dyn Clock>,
    pub ledger: Mutex<Ledger>,
    pub submitted: Mutex<Vec<OrderIntent>>,
    pub on_tick_calls: AtomicUsize,
    pub reconcile_ok: AtomicBool,
}

pub struct Ledger {
    pub cash: f64,
    pub positions: BTreeMap<String, f64>,
}

impl StubExecutor {
    pub fn new(md: Arc<InMemoryMarketData>, clock: Arc<dyn Clock>, cash: f64) -> Self {
        StubExecutor {
            md,
            clock,
            ledger: Mutex::new(Ledger {
                cash,
                positions: BTreeMap::new(),
            }),
            submitted: Mutex::new(vec![]),
            on_tick_calls: AtomicUsize::new(0),
            reconcile_ok: AtomicBool::new(true),
        }
    }

    fn price(&self, symbol: &str, fallback: f64) -> f64 {
        self.md.quote(symbol).map(|q| q.mid()).unwrap_or(fallback)
    }
}

#[async_trait]
impl Executor for StubExecutor {
    async fn submit(&self, intent: OrderIntent) -> anyhow::Result<ExecutionReport> {
        self.submitted.lock().unwrap().push(intent.clone());
        let now = self.clock.now();
        match intent.symbol.as_str() {
            "FAILEXEC" => anyhow::bail!("broker connection refused"),
            "PANICEXEC" => panic!("executor panicked"),
            "REJECTEXEC" => {
                return Ok(ExecutionReport {
                    intent_id: intent.id,
                    at: now,
                    status: ExecStatus::Rejected,
                    orders: vec![],
                    fills: vec![],
                    detail: "venue closed".into(),
                })
            }
            "SCHEDEXEC" => {
                return Ok(ExecutionReport {
                    intent_id: intent.id,
                    at: now,
                    status: ExecStatus::Scheduled,
                    orders: vec![],
                    fills: vec![],
                    detail: "waiting for open".into(),
                })
            }
            _ => {}
        }
        let price = self.price(&intent.symbol, intent.reference_price);
        {
            let mut l = self.ledger.lock().unwrap();
            l.cash -= intent.side.sign() * intent.quantity * price;
            *l.positions.entry(intent.symbol.clone()).or_default() +=
                intent.side.sign() * intent.quantity;
        }
        let order = Order {
            id: new_id(),
            intent_id: intent.id,
            client_order_id: format!("{}-0", intent.id),
            broker: "stub".into(),
            venue: Venue::Crypto,
            symbol: intent.symbol.clone(),
            side: intent.side,
            quantity: intent.quantity,
            order_type: OrderType::Market,
            limit_price: None,
            status: OrderStatus::Filled,
            filled_qty: intent.quantity,
            avg_fill_price: Some(price),
            created_at: now,
            updated_at: now,
            reject_reason: None,
            parent_order_id: None,
        };
        let fill = Fill {
            id: new_id(),
            order_id: order.id,
            intent_id: intent.id,
            event_id: intent.event_id,
            symbol: intent.symbol,
            side: intent.side,
            quantity: intent.quantity,
            price,
            fee: 0.0,
            at: now,
            broker: "stub".into(),
        };
        Ok(ExecutionReport {
            intent_id: intent.id,
            at: now,
            status: ExecStatus::Completed,
            orders: vec![order],
            fills: vec![fill],
            detail: String::new(),
        })
    }

    async fn on_tick(&self) -> anyhow::Result<Vec<ExecutionReport>> {
        self.on_tick_calls.fetch_add(1, Ordering::SeqCst);
        Ok(vec![])
    }

    async fn snapshot(&self) -> PortfolioSnapshot {
        let l = self.ledger.lock().unwrap();
        let positions: Vec<Position> = l
            .positions
            .iter()
            .filter(|(_, q)| **q != 0.0)
            .map(|(s, q)| {
                let px = self.price(s, 100.0);
                Position {
                    symbol: s.clone(),
                    quantity: *q,
                    avg_price: px,
                    market_price: px,
                    market_value: q * px,
                }
            })
            .collect();
        let equity = l.cash + positions.iter().map(|p| p.market_value).sum::<f64>();
        PortfolioSnapshot {
            at: self.clock.now(),
            base_currency: "TRY".into(),
            cash: l.cash,
            positions,
            equity,
            event_exposure: vec![],
            open_orders: 0,
        }
    }

    async fn reconcile(&self) -> anyhow::Result<ReconcileReport> {
        let ok = self.reconcile_ok.load(Ordering::SeqCst);
        Ok(ReconcileReport {
            at: self.clock.now(),
            ok,
            mismatches: if ok {
                vec![]
            } else {
                vec![PositionMismatch {
                    symbol: "BTCTRY".into(),
                    ledger_qty: 10.0,
                    broker_qty: 9.0,
                }]
            },
            detail: if ok {
                "ok".into()
            } else {
                "BTCTRY differs".into()
            },
        })
    }
}

/// Source that releases queued items once `clock.now() >= item.received_at`.
pub struct StubSource {
    pub id: String,
    pub interval: Duration,
    pub clock: Arc<dyn Clock>,
    pub queue: Mutex<VecDeque<RawItem>>,
    /// Remaining number of polls that return `Err`.
    pub fail_polls: AtomicU32,
    /// Remaining number of polls that panic.
    pub panic_polls: AtomicU32,
    pub polls: AtomicUsize,
}

impl StubSource {
    pub fn new(id: &str, clock: Arc<dyn Clock>) -> Self {
        StubSource {
            id: id.into(),
            interval: Duration::from_millis(100),
            clock,
            queue: Mutex::new(VecDeque::new()),
            fail_polls: AtomicU32::new(0),
            panic_polls: AtomicU32::new(0),
            polls: AtomicUsize::new(0),
        }
    }

    pub fn push(&self, item: RawItem) {
        self.queue.lock().unwrap().push_back(item);
    }
}

#[async_trait]
impl Source for StubSource {
    fn id(&self) -> &str {
        &self.id
    }
    fn poll_interval(&self) -> Duration {
        self.interval
    }
    async fn poll(&self) -> anyhow::Result<Vec<RawItem>> {
        self.polls.fetch_add(1, Ordering::SeqCst);
        if self.panic_polls.load(Ordering::SeqCst) > 0 {
            self.panic_polls.fetch_sub(1, Ordering::SeqCst);
            panic!("source panicked");
        }
        if self.fail_polls.load(Ordering::SeqCst) > 0 {
            self.fail_polls.fetch_sub(1, Ordering::SeqCst);
            anyhow::bail!("upstream 503");
        }
        let now = self.clock.now();
        let mut q = self.queue.lock().unwrap();
        let mut out = vec![];
        while q.front().is_some_and(|i| i.received_at <= now) {
            out.extend(q.pop_front());
        }
        Ok(out)
    }
}

/// Feed that sets BTCTRY to a scripted price per minute since `start` (clamped to the last entry).
pub struct StubFeed {
    pub clock: Arc<dyn Clock>,
    pub start: Timestamp,
    pub prices: Vec<f64>,
    pub fail: AtomicBool,
}

#[async_trait]
impl MarketFeed for StubFeed {
    fn id(&self) -> &str {
        "stubfeed"
    }
    fn poll_interval(&self) -> Duration {
        Duration::from_millis(100)
    }
    async fn poll(&self, sink: &InMemoryMarketData) -> anyhow::Result<usize> {
        if self.fail.load(Ordering::SeqCst) {
            anyhow::bail!("feed down");
        }
        let now = self.clock.now();
        let idx = ((now - self.start).num_minutes().max(0) as usize).min(self.prices.len() - 1);
        sink.set_price("BTCTRY", self.prices[idx], now);
        Ok(1)
    }
}

pub struct Harness {
    pub pipeline: Arc<Pipeline>,
    pub clock: Arc<SimClock>,
    pub verifier: Arc<StubVerifier>,
    pub risk: Arc<StubRisk>,
    pub exec: Arc<StubExecutor>,
    pub md: Arc<InMemoryMarketData>,
    pub journal: Journal,
    pub source: Arc<StubSource>,
    pub dir: tempfile::TempDir,
}

pub fn test_config(dir: &std::path::Path) -> PlatformConfig {
    PlatformConfig {
        data_dir: dir.to_path_buf(),
        journal_path: None,
        tick_interval_secs: 5,
        reconcile_secs: 300,
        snapshot_secs: 60,
        stage_timeout_secs: 5,
        // Source learning is covered by its own test; keep the exact-message assertions stable.
        outcomes: at_platform::OutcomesConfig {
            enabled: false,
            ..Default::default()
        },
        ..PlatformConfig::default()
    }
}

pub fn harness() -> Harness {
    harness_with(|_| {}, vec![])
}

pub fn harness_with(
    tweak: impl FnOnce(&mut PlatformConfig),
    feeds: Vec<Arc<dyn MarketFeed>>,
) -> Harness {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = test_config(dir.path());
    tweak(&mut cfg);
    let clock = Arc::new(SimClock::new(t0()));
    let dyn_clock: Arc<dyn Clock> = clock.clone();
    let md = Arc::new(InMemoryMarketData::new());
    md.set_price("BTCTRY", 100.0, t0());
    let verifier = Arc::new(StubVerifier::default());
    let risk = Arc::new(StubRisk::default());
    let exec = Arc::new(StubExecutor::new(md.clone(), dyn_clock.clone(), 10_000.0));
    let source = Arc::new(StubSource::new("stub", dyn_clock.clone()));
    let journal = match &cfg.journal_path {
        Some(p) => Journal::open(p).unwrap(),
        None => Journal::open_in_memory().unwrap(),
    };
    let parts = PipelineParts {
        verifier: verifier.clone(),
        reasoner: Arc::new(StubReasoner),
        risk: risk.clone(),
        executor: exec.clone(),
        sources: vec![source.clone()],
        feeds,
        market_data: md.clone(),
        clock: dyn_clock,
        journal: journal.clone(),
        notifiers: vec![],
        http: Arc::new(CannedHttp::new()),
    };
    let pipeline = Arc::new(Pipeline::new(parts, cfg).unwrap());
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
    }
}

impl Harness {
    /// Queue an item received "now".
    pub fn item(&self, title: &str) -> RawItem {
        let item = raw_item("stub", SourceKind::News, title, "body", self.clock.now());
        self.source.push(item.clone());
        item
    }

    pub fn kinds(&self) -> Vec<String> {
        self.journal
            .range(None, 0, i64::MAX, 10_000)
            .unwrap()
            .into_iter()
            .map(|e| e.kind)
            .collect()
    }

    pub fn alerts(&self) -> Vec<Alert> {
        self.journal
            .range(Some("alert"), 0, i64::MAX, 10_000)
            .unwrap()
            .into_iter()
            .map(|e| match e.message().unwrap() {
                PipelineMessage::Alert(a) => a,
                _ => unreachable!(),
            })
            .collect()
    }

    pub fn advance(&self, secs: i64) {
        self.clock.advance(ChronoDuration::seconds(secs));
    }
}
