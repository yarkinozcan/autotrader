//! Stage interfaces. Each layer crate implements one of these; at-platform wires
//! them together and never depends on concrete layer types.

use std::time::Duration;

use async_trait::async_trait;

use crate::market::InMemoryMarketData;
use crate::models::*;
use crate::universe::Venue;

/// Layer 1: a news, rumor or research source. Poll-based; streaming sources buffer internally.
#[async_trait]
pub trait Source: Send + Sync {
    /// Stable id, matches `RawItem::source_id` prefix and the verification registry.
    fn id(&self) -> &str;
    fn poll_interval(&self) -> Duration;
    /// Items not returned before. Must not return the same item twice.
    async fn poll(&self) -> anyhow::Result<Vec<RawItem>>;
}

/// Layer 1: a market data feed that writes into the shared cache.
#[async_trait]
pub trait MarketFeed: Send + Sync {
    fn id(&self) -> &str;
    fn poll_interval(&self) -> Duration;
    /// Push new quotes/bars into `sink`. Returns the number of updates written.
    async fn poll(&self, sink: &InMemoryMarketData) -> anyhow::Result<usize>;
}

/// Layer 2: deduplication, credibility scoring and event state classification.
#[async_trait]
pub trait Verifier: Send + Sync {
    /// None when the item is noise or an exact repeat.
    async fn process(&self, item: RawItem) -> anyhow::Result<Option<EventUpdate>>;
    /// Feed back whether an event turned out true, to update source credibility.
    async fn record_outcome(&self, event_id: Id, accurate: bool) -> anyhow::Result<()>;
}

/// Layer 3: turns an event update into zero or more signals.
#[async_trait]
pub trait Reasoner: Send + Sync {
    async fn analyze(&self, update: &EventUpdate) -> anyhow::Result<Vec<Signal>>;
}

/// Layer 4: deterministic gatekeeper. Synchronous and pure apart from its own counters.
pub trait RiskGate: Send + Sync {
    fn evaluate(&self, signal: &Signal, portfolio: &PortfolioSnapshot) -> RiskDecision;
    /// Handles event-level changes, e.g. unwinding trades of a debunked rumor.
    fn on_event_update(
        &self,
        update: &EventUpdate,
        portfolio: &PortfolioSnapshot,
    ) -> Option<RiskDecision>;
    /// Updates drawdown tracking; may trip circuit breakers. Returns alerts raised.
    fn on_snapshot(&self, portfolio: &PortfolioSnapshot) -> Vec<Alert>;
    fn mode(&self) -> TradingMode;
    fn set_mode(&self, mode: TradingMode, reason: &str);
}

/// Layer 5: routes intents to brokers and keeps the portfolio ledger.
#[async_trait]
pub trait Executor: Send + Sync {
    /// Idempotent per intent id.
    async fn submit(&self, intent: OrderIntent) -> anyhow::Result<ExecutionReport>;
    /// Advance scheduled intents, TWAP slices, expiries and pending fund orders.
    async fn on_tick(&self) -> anyhow::Result<Vec<ExecutionReport>>;
    async fn snapshot(&self) -> PortfolioSnapshot;
    async fn reconcile(&self) -> anyhow::Result<ReconcileReport>;
    /// Intents accepted but not finished, oldest first (for display and to carry over a restart).
    async fn pending(&self) -> Vec<PendingIntent> {
        Vec::new()
    }
}

/// Uniform broker interface (the blueprint's IExecutionAdapter).
#[async_trait]
pub trait BrokerAdapter: Send + Sync {
    fn name(&self) -> &str;
    fn venues(&self) -> Vec<Venue>;
    /// True if this adapter moves real money. Live adapters are refused unless the live lock is open.
    fn is_live(&self) -> bool;
    /// Must be idempotent on `order.client_order_id`.
    async fn place(&self, order: &Order) -> anyhow::Result<BrokerAck>;
    async fn cancel(&self, client_order_id: &str) -> anyhow::Result<()>;
    /// Poll a previously placed order (for orders that fill later, e.g. TEFAS at next NAV).
    async fn poll_order(&self, client_order_id: &str) -> anyhow::Result<BrokerAck>;
    async fn positions(&self) -> anyhow::Result<Vec<BrokerPosition>>;
    /// Cash in the base currency.
    async fn cash(&self) -> anyhow::Result<f64>;
}
