//! Domain types shared by every layer. These are the wire format between layers,
//! the journal format, and the audit format. Change them only in at-core.

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::universe::Venue;

pub type Timestamp = DateTime<Utc>;
pub type Id = Uuid;

/// New random id. Ids are never used for ordering or decisions, only identity.
pub fn new_id() -> Id {
    Uuid::new_v4()
}

// ---------------------------------------------------------------------------
// Layer 1: raw intelligence
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SourceKind {
    /// Central banks, regulators, KAP, ministries, official statements.
    Official,
    /// Primary news agencies (Reuters, Bloomberg, AA, AP...).
    NewsWire,
    /// Other news outlets and RSS feeds.
    News,
    /// X, Telegram, Reddit and other social sources.
    Social,
    /// arXiv, GitHub security advisories, research blogs, patents.
    Research,
    /// Defense / foreign-policy feeds, flight and maritime anomaly alerts.
    Geopolitical,
}

/// One piece of text captured by a source adapter. Untrusted input.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RawItem {
    pub id: Id,
    /// Key into the verification source registry, e.g. "tcmb_press" or "x:somejournalist".
    pub source_id: String,
    pub source_kind: SourceKind,
    /// When this system received the item (from the injected Clock).
    pub received_at: Timestamp,
    /// When the source says it was published, if known.
    pub published_at: Option<Timestamp>,
    pub title: String,
    pub body: String,
    pub url: Option<String>,
    pub author: Option<String>,
    /// ISO 639-1 code when known ("tr", "en").
    pub lang: Option<String>,
    #[serde(default)]
    pub metadata: BTreeMap<String, String>,
}

// ---------------------------------------------------------------------------
// Layer 2: verified events
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EventState {
    /// Single or informal source.
    Rumor,
    /// Corroborated by multiple independent sources.
    Developing,
    /// Verified by an official institution or primary agency.
    Confirmed,
    /// Officially denied or retracted. Terminal.
    Debunked,
}

impl EventState {
    /// Ordering used for "at least" comparisons. Debunked is outside the ladder.
    pub fn rank(self) -> u8 {
        match self {
            EventState::Rumor => 0,
            EventState::Developing => 1,
            EventState::Confirmed => 2,
            EventState::Debunked => 0,
        }
    }

    pub fn at_least(self, other: EventState) -> bool {
        self != EventState::Debunked && self.rank() >= other.rank()
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Event {
    pub id: Id,
    pub first_seen: Timestamp,
    pub last_updated: Timestamp,
    pub state: EventState,
    pub title: String,
    pub summary: String,
    pub item_ids: Vec<Id>,
    /// Distinct source ids that reported this event.
    pub source_ids: Vec<String>,
    /// Count of independent sources after collapsing syndication groups.
    pub independent_sources: u32,
    /// Combined credibility in [0, 1].
    pub credibility: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "type")]
pub enum EventChange {
    New,
    Corroborated,
    StateChanged { from: EventState },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EventUpdate {
    pub id: Id,
    pub at: Timestamp,
    pub event: Event,
    pub change: EventChange,
    /// The item that caused this update.
    pub trigger_item: RawItem,
}

// ---------------------------------------------------------------------------
// Layer 3: signals
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Direction {
    Bullish,
    Bearish,
}

impl Direction {
    pub fn sign(self) -> f64 {
        match self {
            Direction::Bullish => 1.0,
            Direction::Bearish => -1.0,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CatalystType {
    Technology,
    MonetaryPolicy,
    Geopolitical,
    Political,
    Regulatory,
    Corporate,
    Macro,
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TimeHorizon {
    Intraday,
    Days,
    Weeks,
    Months,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Urgency {
    Normal,
    Urgent,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Stance {
    Support,
    Oppose,
    Neutral,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgentNote {
    /// e.g. "macro_rates", "devils_advocate".
    pub agent: String,
    pub stance: Stance,
    pub text: String,
    /// Change this agent applied to confidence (negative for penalties).
    pub confidence_delta: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PricedInCheck {
    pub reference_price: Option<f64>,
    pub price_now: Option<f64>,
    /// price_now / reference_price - 1.
    pub move_since_first_seen: Option<f64>,
    /// Move divided by expected volatility over the elapsed time.
    pub abnormal_z: Option<f64>,
    /// Share of the expected move already realised in the signal's direction, in [0, 1].
    pub priced_in_fraction: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct ReasoningTrace {
    /// Human-readable graph paths, e.g. "quantum_break -(-0.9)-> ecdsa_security -(+0.8)-> BTCTRY".
    pub graph_paths: Vec<String>,
    pub notes: Vec<AgentNote>,
    pub counter_argument: Option<String>,
    pub priced_in: Option<PricedInCheck>,
    /// Model ids used, e.g. "claude-sonnet-5-5" or "rule-based".
    pub model: String,
    /// Confidence before penalties.
    pub raw_confidence: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Signal {
    pub id: Id,
    pub event_id: Id,
    pub created_at: Timestamp,
    pub symbol: String,
    pub direction: Direction,
    /// Final confidence in [0, 1] after all penalties.
    pub confidence: f64,
    /// Expected absolute price move as a fraction, e.g. 0.05 = 5%.
    pub expected_move: f64,
    pub event_state: EventState,
    /// Combined credibility of the event's independent sources when the signal was made, in [0, 1].
    /// Defaults to 1.0 (full backing) when absent, e.g. in journals written before this field existed.
    #[serde(default = "full_backing")]
    pub event_credibility: f64,
    /// Independent sources behind the event when the signal was made.
    #[serde(default)]
    pub independent_sources: u32,
    pub catalyst: CatalystType,
    pub horizon: TimeHorizon,
    pub urgency: Urgency,
    pub reasoning: ReasoningTrace,
}

fn full_backing() -> f64 {
    1.0
}

// ---------------------------------------------------------------------------
// Portfolio
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Position {
    pub symbol: String,
    /// Units held. Negative only if shorting was explicitly enabled.
    pub quantity: f64,
    /// Average entry price in the asset's own currency.
    pub avg_price: f64,
    /// Latest mark in the asset's own currency.
    pub market_price: f64,
    /// quantity * market_price converted to the base currency.
    pub market_value: f64,
}

/// Quantity of `symbol` currently attributed to trades caused by `event_id`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EventExposure {
    pub event_id: Id,
    pub symbol: String,
    /// Signed units: positive if the event caused buying, negative if selling.
    pub quantity: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PortfolioSnapshot {
    pub at: Timestamp,
    pub base_currency: String,
    /// Cash in the base currency.
    pub cash: f64,
    pub positions: Vec<Position>,
    /// cash + sum(position.market_value).
    pub equity: f64,
    pub event_exposure: Vec<EventExposure>,
    pub open_orders: u32,
}

impl PortfolioSnapshot {
    pub fn position(&self, symbol: &str) -> Option<&Position> {
        self.positions.iter().find(|p| p.symbol == symbol)
    }

    pub fn quantity(&self, symbol: &str) -> f64 {
        self.position(symbol).map(|p| p.quantity).unwrap_or(0.0)
    }

    /// Market value of `symbol` as a fraction of equity (0 if equity <= 0).
    pub fn weight(&self, symbol: &str) -> f64 {
        if self.equity <= 0.0 {
            return 0.0;
        }
        self.position(symbol)
            .map(|p| p.market_value / self.equity)
            .unwrap_or(0.0)
    }

    pub fn gross_exposure(&self) -> f64 {
        self.positions.iter().map(|p| p.market_value.abs()).sum()
    }

    pub fn exposure_for_event(&self, event_id: Id) -> impl Iterator<Item = &EventExposure> {
        self.event_exposure
            .iter()
            .filter(move |e| e.event_id == event_id)
    }
}

// ---------------------------------------------------------------------------
// Layer 4: risk decisions and order intents
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Side {
    Buy,
    Sell,
}

impl Side {
    pub fn sign(self) -> f64 {
        match self {
            Side::Buy => 1.0,
            Side::Sell => -1.0,
        }
    }
    pub fn opposite(self) -> Side {
        match self {
            Side::Buy => Side::Sell,
            Side::Sell => Side::Buy,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IntentKind {
    /// Cut an existing position.
    Reduce,
    /// Add to or open a long position.
    Increase,
    /// Offsetting trade in a correlated, open market.
    Hedge,
    /// Reverse an earlier event-driven trade (e.g. after a debunk) or lift a hedge.
    Unwind,
    /// Buy a safe haven with proceeds of a reduction.
    Rotate,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    Approved,
    /// Approved with a smaller size or different instruments than asked.
    Modified,
    Rejected,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TradingMode {
    Normal,
    /// Only Reduce and Unwind intents allowed.
    ReduceOnly,
    /// No intents at all.
    Halted,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CheckResult {
    pub name: String,
    pub passed: bool,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OrderIntent {
    pub id: Id,
    pub decision_id: Id,
    pub signal_id: Option<Id>,
    pub event_id: Option<Id>,
    pub created_at: Timestamp,
    pub symbol: String,
    pub side: Side,
    /// Units, already rounded to the asset's lot size. Always > 0.
    pub quantity: f64,
    pub kind: IntentKind,
    pub urgency: Urgency,
    /// Price the risk engine sized against.
    pub reference_price: f64,
    /// Worst acceptable price (protection band). None = no limit.
    pub limit_price: Option<f64>,
    /// Do not execute before this time (market closed, cut-off passed, scheduled unwind).
    pub not_before: Option<Timestamp>,
    /// Drop the intent if not executed by this time.
    pub expires_at: Timestamp,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RiskDecision {
    pub id: Id,
    pub signal_id: Option<Id>,
    pub event_id: Option<Id>,
    pub at: Timestamp,
    pub verdict: Verdict,
    pub reasons: Vec<String>,
    pub checks: Vec<CheckResult>,
    pub intents: Vec<OrderIntent>,
}

// ---------------------------------------------------------------------------
// Layer 5: orders and fills
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OrderType {
    Market,
    Limit,
    /// Immediate-or-cancel with a limit price.
    Ioc,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OrderStatus {
    New,
    Submitted,
    PartiallyFilled,
    Filled,
    Cancelled,
    Rejected,
    Expired,
}

impl OrderStatus {
    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            OrderStatus::Filled
                | OrderStatus::Cancelled
                | OrderStatus::Rejected
                | OrderStatus::Expired
        )
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Order {
    pub id: Id,
    pub intent_id: Id,
    /// Deterministic id sent to the broker for idempotency: "<intent_id>-<slice>".
    pub client_order_id: String,
    pub broker: String,
    pub venue: Venue,
    pub symbol: String,
    pub side: Side,
    pub quantity: f64,
    pub order_type: OrderType,
    pub limit_price: Option<f64>,
    pub status: OrderStatus,
    pub filled_qty: f64,
    pub avg_fill_price: Option<f64>,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
    pub reject_reason: Option<String>,
    /// Set on TWAP child slices.
    pub parent_order_id: Option<Id>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Fill {
    pub id: Id,
    pub order_id: Id,
    pub intent_id: Id,
    pub event_id: Option<Id>,
    pub symbol: String,
    pub side: Side,
    pub quantity: f64,
    /// Price in the asset's own currency.
    pub price: f64,
    /// Fee in the base currency.
    pub fee: f64,
    pub at: Timestamp,
    pub broker: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecStatus {
    /// Fully executed.
    Completed,
    /// Accepted, waiting for not_before, market open, or TWAP slices.
    Scheduled,
    /// Some quantity filled, rest pending or cancelled.
    Partial,
    Rejected,
    Expired,
    Failed,
}

/// Where an unfinished intent stands in the execution engine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PendingStage {
    /// A rotation buy waiting for the sale it is paired with.
    WaitingForSale,
    /// Waiting for its start time or for the market to open.
    Scheduled,
    /// Sent to the broker; waiting for fills (resting limit, TWAP slices, delayed price, fund NAV).
    Working,
}

/// An intent that has not finished executing. `intent.quantity` is what is still to be traded.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PendingIntent {
    pub intent: OrderIntent,
    pub stage: PendingStage,
    /// When it will next try to trade (start time / market open), if known.
    pub release_at: Option<Timestamp>,
    /// Quantity already filled before this point.
    pub filled_qty: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExecutionReport {
    pub intent_id: Id,
    pub at: Timestamp,
    pub status: ExecStatus,
    /// Orders created or changed by this call.
    pub orders: Vec<Order>,
    /// Fills produced by this call.
    pub fills: Vec<Fill>,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BrokerFill {
    pub quantity: f64,
    pub price: f64,
    pub fee: f64,
    pub at: Timestamp,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BrokerAck {
    pub broker_order_id: String,
    pub status: OrderStatus,
    pub fills: Vec<BrokerFill>,
    pub reject_reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BrokerPosition {
    pub symbol: String,
    pub quantity: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PositionMismatch {
    pub symbol: String,
    pub ledger_qty: f64,
    pub broker_qty: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReconcileReport {
    pub at: Timestamp,
    pub ok: bool,
    pub mismatches: Vec<PositionMismatch>,
    pub detail: String,
}

// ---------------------------------------------------------------------------
// Operations
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    Info,
    Warning,
    Critical,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Alert {
    pub id: Id,
    pub at: Timestamp,
    pub severity: Severity,
    /// Component that raised it, e.g. "risk.circuit_breaker".
    pub source: String,
    pub message: String,
    pub related_ids: Vec<Id>,
}

impl Alert {
    pub fn new(
        at: Timestamp,
        severity: Severity,
        source: &str,
        message: impl Into<String>,
    ) -> Self {
        Alert {
            id: new_id(),
            at,
            severity,
            source: source.to_string(),
            message: message.into(),
            related_ids: Vec::new(),
        }
    }
}

// ---------------------------------------------------------------------------
// Journal envelope: every message that crosses a layer boundary.
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind", content = "data")]
pub enum PipelineMessage {
    RawItem(RawItem),
    EventUpdate(EventUpdate),
    Signal(Signal),
    RiskDecision(RiskDecision),
    Order(Order),
    Fill(Fill),
    Alert(Alert),
    Snapshot(PortfolioSnapshot),
}

/// Identity and causality of a journal entry, used for audit traces.
#[derive(Debug, Clone, PartialEq)]
pub struct TraceKeys {
    /// Primary id of the entry.
    pub id: Id,
    /// Other ids this entry answers to (event id for an update, intent ids for a decision).
    pub aliases: Vec<Id>,
    /// Ids of the entries (or aliases) that caused this one.
    pub parents: Vec<Id>,
}

impl PipelineMessage {
    pub fn kind(&self) -> &'static str {
        match self {
            PipelineMessage::RawItem(_) => "raw_item",
            PipelineMessage::EventUpdate(_) => "event_update",
            PipelineMessage::Signal(_) => "signal",
            PipelineMessage::RiskDecision(_) => "risk_decision",
            PipelineMessage::Order(_) => "order",
            PipelineMessage::Fill(_) => "fill",
            PipelineMessage::Alert(_) => "alert",
            PipelineMessage::Snapshot(_) => "snapshot",
        }
    }

    pub fn at(&self) -> Timestamp {
        match self {
            PipelineMessage::RawItem(m) => m.received_at,
            PipelineMessage::EventUpdate(m) => m.at,
            PipelineMessage::Signal(m) => m.created_at,
            PipelineMessage::RiskDecision(m) => m.at,
            PipelineMessage::Order(m) => m.updated_at,
            PipelineMessage::Fill(m) => m.at,
            PipelineMessage::Alert(m) => m.at,
            PipelineMessage::Snapshot(m) => m.at,
        }
    }

    pub fn trace_keys(&self) -> TraceKeys {
        match self {
            PipelineMessage::RawItem(m) => TraceKeys {
                id: m.id,
                aliases: vec![],
                parents: vec![],
            },
            PipelineMessage::EventUpdate(m) => TraceKeys {
                id: m.id,
                aliases: vec![m.event.id],
                parents: vec![m.trigger_item.id],
            },
            PipelineMessage::Signal(m) => TraceKeys {
                id: m.id,
                aliases: vec![],
                parents: vec![m.event_id],
            },
            PipelineMessage::RiskDecision(m) => TraceKeys {
                id: m.id,
                aliases: m.intents.iter().map(|i| i.id).collect(),
                parents: match (m.signal_id, m.event_id) {
                    (Some(s), _) => vec![s],
                    (None, Some(e)) => vec![e],
                    (None, None) => vec![],
                },
            },
            PipelineMessage::Order(m) => TraceKeys {
                id: m.id,
                aliases: vec![],
                parents: vec![m.intent_id],
            },
            PipelineMessage::Fill(m) => TraceKeys {
                id: m.id,
                aliases: vec![],
                parents: vec![m.order_id],
            },
            PipelineMessage::Alert(m) => TraceKeys {
                id: m.id,
                aliases: vec![],
                parents: m.related_ids.clone(),
            },
            PipelineMessage::Snapshot(_) => TraceKeys {
                id: new_id(),
                aliases: vec![],
                parents: vec![],
            },
        }
    }
}
