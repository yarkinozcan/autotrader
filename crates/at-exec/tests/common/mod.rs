#![allow(dead_code)]

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use at_core::testkit::{sample_market_data, sample_prices, sample_universe, t0, FixedCalendar};
use at_core::*;
use at_exec::{
    CalendarConfig, ExecConfig, ExecutionEngine, PaperBroker, PaperConfig, StandardCalendar,
};
use chrono::Duration;

pub struct H {
    pub engine: ExecutionEngine,
    pub broker: Arc<PaperBroker>,
    pub md: Arc<InMemoryMarketData>,
    pub clock: Arc<SimClock>,
    pub fixed: Option<Arc<FixedCalendar>>,
}

/// Zero-slippage config so arithmetic in assertions is exact; retries without sleeping.
pub fn test_cfg() -> ExecConfig {
    ExecConfig {
        retry_backoff_ms: 0,
        paper: PaperConfig {
            slippage_bps: 0.0,
            urgent_extra_slippage_bps: 0.0,
            half_spread_bps: 0.0,
            ..Default::default()
        },
        ..Default::default()
    }
}

pub fn harness(cfg: ExecConfig) -> H {
    let fixed = Arc::new(FixedCalendar::all_open());
    let mut h = build(cfg, fixed.clone());
    h.fixed = Some(fixed);
    h
}

pub fn harness_std(cfg: ExecConfig) -> H {
    let cal = Arc::new(StandardCalendar::new(CalendarConfig::default()).unwrap());
    build(cfg, cal)
}

fn build(cfg: ExecConfig, cal: Arc<dyn MarketCalendar>) -> H {
    let md = Arc::new(sample_market_data(t0()));
    let clock = Arc::new(SimClock::new(t0()));
    let universe = Arc::new(sample_universe());
    let broker = Arc::new(PaperBroker::new(
        cfg.paper.clone(),
        universe.clone(),
        md.clone(),
        cal.clone(),
        clock.clone(),
    ));
    let engine = ExecutionEngine::new(
        cfg,
        vec![broker.clone()],
        universe,
        md.clone(),
        cal,
        clock.clone(),
    )
    .unwrap();
    H {
        engine,
        broker,
        md,
        clock,
        fixed: None,
    }
}

impl H {
    /// Move the clock and refresh every sample quote to "now" so quotes are never stale.
    pub fn advance(&self, d: Duration) {
        self.clock.advance(d);
        self.refresh();
    }
    pub fn refresh(&self) {
        for (s, p) in sample_prices() {
            self.md.set_price(s, p, self.clock.now());
        }
    }
}

pub fn intent(symbol: &str, side: Side, qty: f64) -> OrderIntent {
    OrderIntent {
        id: new_id(),
        decision_id: new_id(),
        signal_id: None,
        event_id: None,
        created_at: t0(),
        symbol: symbol.into(),
        side,
        quantity: qty,
        kind: IntentKind::Increase,
        urgency: Urgency::Normal,
        reference_price: sample_prices()[symbol],
        limit_price: None,
        not_before: None,
        expires_at: t0() + Duration::days(1),
    }
}

/// Scriptable adapter for routing, live-lock and bad-fill tests.
pub struct StubAdapter {
    pub name: String,
    pub venues: Vec<Venue>,
    pub live: bool,
    /// Price of the single full fill returned by `place`.
    pub fill_price: f64,
    pub placed: Mutex<Vec<String>>,
}

impl StubAdapter {
    pub fn new(name: &str, live: bool, fill_price: f64) -> Self {
        StubAdapter {
            name: name.into(),
            venues: vec![
                Venue::Bist,
                Venue::Tefas,
                Venue::Crypto,
                Venue::GoldSpot,
                Venue::CmeGlobex,
                Venue::Fx,
            ],
            live,
            fill_price,
            placed: Mutex::new(Vec::new()),
        }
    }
}

#[async_trait]
impl BrokerAdapter for StubAdapter {
    fn name(&self) -> &str {
        &self.name
    }
    fn venues(&self) -> Vec<Venue> {
        self.venues.clone()
    }
    fn is_live(&self) -> bool {
        self.live
    }
    async fn place(&self, order: &Order) -> anyhow::Result<BrokerAck> {
        self.placed
            .lock()
            .unwrap()
            .push(order.client_order_id.clone());
        Ok(BrokerAck {
            broker_order_id: "stub".into(),
            status: OrderStatus::Filled,
            fills: vec![BrokerFill {
                quantity: order.quantity,
                price: self.fill_price,
                fee: 0.0,
                at: t0(),
            }],
            reject_reason: None,
        })
    }
    async fn cancel(&self, _: &str) -> anyhow::Result<()> {
        Ok(())
    }
    async fn poll_order(&self, _: &str) -> anyhow::Result<BrokerAck> {
        anyhow::bail!("stub has no orders")
    }
    async fn positions(&self) -> anyhow::Result<Vec<BrokerPosition>> {
        Ok(vec![])
    }
    async fn cash(&self) -> anyhow::Result<f64> {
        Ok(1_000_000.0)
    }
}

pub fn stub_engine(
    cfg: ExecConfig,
    adapters: Vec<Arc<dyn BrokerAdapter>>,
    env: impl Fn(&str) -> Option<String> + Send + Sync + 'static,
) -> anyhow::Result<ExecutionEngine> {
    let md = Arc::new(sample_market_data(t0()));
    ExecutionEngine::new_with_env(
        cfg,
        adapters,
        Arc::new(sample_universe()),
        md,
        Arc::new(FixedCalendar::all_open()),
        Arc::new(SimClock::new(t0())),
        Arc::new(env),
    )
}
