//! [`ExecutionEngine`]: routing, scheduling, TWAP, order state machine, ledger and reconciliation.
//!
//! All mutable state lives behind one async mutex that is held for the duration of each public call
//! (including broker round-trips and retry backoff). That serialises submits, ticks and
//! reconciliation, which keeps the ledger and order books trivially consistent at the cost of
//! throughput; this system trades a handful of orders per hour.
//!
//! Order construction rules:
//! * Urgent: one IOC at `limit_price` (Market if none).
//! * Normal: Limit at `limit_price` (Market if none); above `twap_threshold` (base currency) split
//!   into `twap_slices` Limit children released every `twap_interval_secs` under a parent order.
//! * TEFAS: never IOC and never TWAP (one NAV per day): Limit if a limit price exists, else Market.
//! * Closed venue or `not_before` in the future: the intent is Scheduled and released by `on_tick`.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration as StdDuration;

use async_trait::async_trait;
use at_core::{
    new_id, to_base, AssetUniverse, BrokerAck, BrokerAdapter, BrokerFill, Clock, ExecStatus,
    ExecutionReport, Executor, Fill, Id, IntentKind, MarketCalendar, MarketData, Order,
    OrderIntent, OrderStatus, OrderType, PendingIntent, PendingStage, PortfolioSnapshot,
    PositionMismatch, ReconcileReport, Timestamp, Urgency, Venue,
};
use chrono::Duration;
use tokio::sync::Mutex;

use crate::config::ExecConfig;
use crate::ledger::Ledger;
use crate::live_lock::check_live_lock;
use crate::state_machine::{transition, IllegalTransition};
use crate::twap::plan_slices;
use crate::valid_price;

/// Environment lookup used by the live lock (injectable for tests).
pub type EnvLookup = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

/// Relative tolerance when deciding an order is completely filled.
const FILL_EPS: f64 = 1e-9;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// Rotate leg waiting for the Reduce legs of its decision to resolve.
    Waiting,
    /// Waiting for `release_at` (not_before / venue open).
    Scheduled,
    /// Orders created; slices or fills pending.
    Working,
    Finished,
}

#[derive(Debug, Clone, Copy)]
struct Route {
    adapter: usize,
    venue: Venue,
}

#[derive(Debug)]
struct IntentRecord {
    intent: OrderIntent,
    route: Option<Route>,
    phase: Phase,
    release_at: Option<Timestamp>,
    parent: Option<Id>,
    /// Child (or single) orders in creation order.
    orders: Vec<Id>,
    slices: Vec<f64>,
    next_slice: usize,
    next_slice_at: Option<Timestamp>,
    filled_qty: f64,
    failure: Option<String>,
    expired: bool,
    outcome: Option<ExecStatus>,
    /// Rotate legs: expiry window that starts when the parent reductions resolve.
    waiting_window: Option<Duration>,
}

impl IntentRecord {
    fn new(intent: OrderIntent, route: Option<Route>) -> Self {
        IntentRecord {
            intent,
            route,
            phase: Phase::Scheduled,
            release_at: None,
            parent: None,
            orders: Vec::new(),
            slices: Vec::new(),
            next_slice: 0,
            next_slice_at: None,
            filled_qty: 0.0,
            failure: None,
            expired: false,
            outcome: None,
            waiting_window: None,
        }
    }

    fn status(&self) -> ExecStatus {
        match (self.phase, self.outcome) {
            (Phase::Finished, Some(s)) => s,
            (Phase::Scheduled | Phase::Waiting, _) => ExecStatus::Scheduled,
            _ if self.filled_qty > 0.0 => ExecStatus::Partial,
            _ => ExecStatus::Scheduled,
        }
    }
}

#[derive(Debug)]
struct OrderEntry {
    order: Order,
    adapter: usize,
    /// Number of the broker's cumulative fills already booked.
    applied_fills: usize,
    /// TWAP parent: never sent to a broker.
    is_parent: bool,
}

struct State {
    ledger: Ledger,
    intents: BTreeMap<Id, IntentRecord>,
    /// Unfinished intents in submission order.
    active: Vec<Id>,
    orders: BTreeMap<Id, OrderEntry>,
}

/// What one public call changed, for the `ExecutionReport`.
#[derive(Default)]
struct Touch {
    orders: Vec<Id>,
    fills: Vec<Fill>,
    notes: Vec<String>,
}

impl Touch {
    fn order(&mut self, id: Id) {
        if !self.orders.contains(&id) {
            self.orders.push(id);
        }
    }
    fn changed(&self) -> bool {
        !(self.orders.is_empty() && self.fills.is_empty() && self.notes.is_empty())
    }
}

/// The Layer 5 executor.
pub struct ExecutionEngine {
    cfg: ExecConfig,
    adapters: Vec<Arc<dyn BrokerAdapter>>,
    universe: Arc<AssetUniverse>,
    md: Arc<dyn MarketData>,
    calendar: Arc<dyn MarketCalendar>,
    clock: Arc<dyn Clock>,
    state: Mutex<State>,
}

impl ExecutionEngine {
    /// Build the engine, reading the live-lock acknowledgement from the process environment.
    ///
    /// Fails if the config is invalid, no adapter is given, adapter names collide, or an adapter
    /// reports `is_live()` while the live lock is closed.
    pub fn new(
        cfg: ExecConfig,
        adapters: Vec<Arc<dyn BrokerAdapter>>,
        universe: Arc<AssetUniverse>,
        md: Arc<dyn MarketData>,
        calendar: Arc<dyn MarketCalendar>,
        clock: Arc<dyn Clock>,
    ) -> anyhow::Result<Self> {
        Self::new_with_env(
            cfg,
            adapters,
            universe,
            md,
            calendar,
            clock,
            Arc::new(|k| std::env::var(k).ok()),
        )
    }

    /// Like [`ExecutionEngine::new`] with an injected environment lookup (for tests).
    pub fn new_with_env(
        cfg: ExecConfig,
        adapters: Vec<Arc<dyn BrokerAdapter>>,
        universe: Arc<AssetUniverse>,
        md: Arc<dyn MarketData>,
        calendar: Arc<dyn MarketCalendar>,
        clock: Arc<dyn Clock>,
        env: EnvLookup,
    ) -> anyhow::Result<Self> {
        cfg.validate()?;
        if adapters.is_empty() {
            anyhow::bail!("at least one broker adapter is required");
        }
        let mut names: Vec<&str> = adapters.iter().map(|a| a.name()).collect();
        names.sort_unstable();
        if names.windows(2).any(|w| w[0] == w[1]) {
            anyhow::bail!("broker adapter names must be unique");
        }
        let live: Vec<String> = adapters
            .iter()
            .filter(|a| a.is_live())
            .map(|a| a.name().to_string())
            .collect();
        check_live_lock(cfg.mode, &live, env.as_ref())?;
        let ledger = Ledger::new(universe.base_currency(), cfg.starting_cash);
        let state = State {
            ledger,
            intents: BTreeMap::new(),
            active: Vec::new(),
            orders: BTreeMap::new(),
        };
        Ok(ExecutionEngine {
            cfg,
            adapters,
            universe,
            md,
            calendar,
            clock,
            state: Mutex::new(state),
        })
    }

    /// Carry on from a saved portfolio after a restart: the ledger takes the snapshot's cash,
    /// positions, marks and event exposure. Refused once the engine has seen any order, so it can
    /// only be used at start-up. The broker must be restored to match (see
    /// [`crate::PaperBroker::restore`]), or reconciliation will report a mismatch.
    pub async fn restore_portfolio(&self, snap: &PortfolioSnapshot) -> anyhow::Result<()> {
        let mut st = self.state.lock().await;
        anyhow::ensure!(
            st.orders.is_empty() && st.intents.is_empty(),
            "portfolio can only be restored before trading starts"
        );
        st.ledger.restore(snap);
        Ok(())
    }

    /// The configuration in force.
    pub fn config(&self) -> &ExecConfig {
        &self.cfg
    }

    /// Cumulative realized PnL in the base currency (before fees).
    pub async fn realized_pnl(&self) -> f64 {
        self.state.lock().await.ledger.realized_pnl()
    }

    /// Cumulative fees in the base currency.
    pub async fn fees_paid(&self) -> f64 {
        self.state.lock().await.ledger.fees_paid()
    }

    /// Look up an order (including TWAP parents) by id.
    pub async fn order(&self, id: Id) -> Option<Order> {
        self.state
            .lock()
            .await
            .orders
            .get(&id)
            .map(|e| e.order.clone())
    }

    /// All orders of an intent (TWAP parent first), sorted by client order id.
    pub async fn orders_for_intent(&self, intent_id: Id) -> Vec<Order> {
        let st = self.state.lock().await;
        let mut v: Vec<Order> = st
            .orders
            .values()
            .filter(|e| e.order.intent_id == intent_id)
            .map(|e| e.order.clone())
            .collect();
        v.sort_by(|a, b| {
            (a.parent_order_id.is_some(), &a.client_order_id)
                .cmp(&(b.parent_order_id.is_some(), &b.client_order_id))
        });
        v
    }

    fn route(&self, venue: Venue) -> Option<usize> {
        self.adapters
            .iter()
            .position(|a| a.venues().contains(&venue))
    }

    /// Static validation and routing. `Err` is the rejection reason.
    fn validate(&self, intent: &OrderIntent) -> Result<Route, String> {
        let asset = self
            .universe
            .get(&intent.symbol)
            .ok_or_else(|| format!("unknown symbol {}", intent.symbol))?;
        if !asset.tradeable {
            return Err(format!("{} is not tradeable", intent.symbol));
        }
        if !intent.quantity.is_finite() || intent.quantity <= 0.0 {
            return Err(format!("invalid quantity {}", intent.quantity));
        }
        if !valid_price(intent.reference_price) {
            return Err(format!(
                "invalid reference price {}",
                intent.reference_price
            ));
        }
        if intent.limit_price.is_some_and(|l| !valid_price(l)) {
            return Err("invalid limit price".to_string());
        }
        let adapter = self
            .route(asset.venue)
            .ok_or_else(|| format!("no broker adapter serves venue {:?}", asset.venue))?;
        Ok(Route {
            adapter,
            venue: asset.venue,
        })
    }

    fn order_params(intent: &OrderIntent, venue: Venue) -> (OrderType, Option<f64>) {
        let limit = intent.limit_price;
        // TEFAS executes at an unknown next NAV: a limit cannot be expressed, so always send a
        // Market (NAV) order without a limit price.
        if venue == Venue::Tefas {
            return (OrderType::Market, None);
        }
        let ty = match (venue, intent.urgency, limit) {
            (_, _, None) => OrderType::Market,
            (_, Urgency::Urgent, Some(_)) => OrderType::Ioc,
            (_, Urgency::Normal, Some(_)) => OrderType::Limit,
        };
        (ty, limit)
    }

    // ---------------------------------------------------------------- submit

    async fn submit_locked(&self, st: &mut State, intent: OrderIntent) -> ExecutionReport {
        let now = self.clock.now();
        let id = intent.id;
        if let Some(rec) = st.intents.get(&id) {
            return ExecutionReport {
                intent_id: id,
                at: now,
                status: rec.status(),
                orders: Vec::new(),
                fills: Vec::new(),
                detail: "duplicate intent id; no action taken".to_string(),
            };
        }
        let route = match self.validate(&intent) {
            Ok(r) => r,
            Err(reason) => {
                tracing::warn!(intent = %id, %reason, "intent rejected");
                return Self::reject_unrouted(st, intent, ExecStatus::Rejected, reason, now);
            }
        };
        let depends = intent.kind == IntentKind::Rotate
            && st.intents.values().any(|r| {
                r.intent.decision_id == intent.decision_id && r.intent.kind == IntentKind::Reduce
            });
        if depends {
            let start = intent
                .not_before
                .map_or(intent.created_at, |nb| nb.max(intent.created_at));
            let window = intent.expires_at - start;
            if window <= Duration::zero() {
                return Self::reject_unrouted(
                    st,
                    intent,
                    ExecStatus::Expired,
                    "intent already expired".to_string(),
                    now,
                );
            }
            let mut rec = IntentRecord::new(intent, Some(route));
            rec.phase = Phase::Waiting;
            rec.waiting_window = Some(window);
            st.intents.insert(id, rec);
            st.active.push(id);
            let mut touch = Touch::default();
            touch
                .notes
                .push("waiting for reduction legs of the same decision".to_string());
            self.resolve_rotate(st, id, now, &mut touch).await;
            return Self::report(st, id, now, touch);
        }
        if intent.expires_at <= now {
            return Self::reject_unrouted(
                st,
                intent,
                ExecStatus::Expired,
                "intent already expired".to_string(),
                now,
            );
        }
        let earliest = intent.not_before.map_or(now, |nb| nb.max(now));
        let release = self.calendar.next_open(route.venue, earliest);
        if release >= intent.expires_at {
            return Self::reject_unrouted(
                st,
                intent,
                ExecStatus::Expired,
                format!("cannot execute before expiry (earliest {release})"),
                now,
            );
        }
        let mut rec = IntentRecord::new(intent, Some(route));
        let mut touch = Touch::default();
        st.active.push(id);
        if release > now {
            rec.release_at = Some(release);
            touch.notes.push(format!("scheduled until {release}"));
            st.intents.insert(id, rec);
        } else {
            st.intents.insert(id, rec);
            self.start_working(st, id, now, &mut touch).await;
            self.settle(st, id, now, &mut touch);
        }
        Self::report(st, id, now, touch)
    }

    fn reject_unrouted(
        st: &mut State,
        intent: OrderIntent,
        status: ExecStatus,
        reason: String,
        now: Timestamp,
    ) -> ExecutionReport {
        let id = intent.id;
        let mut rec = IntentRecord::new(intent, None);
        rec.phase = Phase::Finished;
        rec.outcome = Some(status);
        st.intents.insert(id, rec);
        ExecutionReport {
            intent_id: id,
            at: now,
            status,
            orders: Vec::new(),
            fills: Vec::new(),
            detail: reason,
        }
    }

    /// Finish an already-routed intent with no orders (e.g. no FX rate).
    fn reject_record(
        st: &mut State,
        id: Id,
        status: ExecStatus,
        reason: String,
        touch: &mut Touch,
    ) {
        if let Some(rec) = st.intents.get_mut(&id) {
            rec.phase = Phase::Finished;
            rec.outcome = Some(status);
            rec.next_slice = rec.slices.len();
        }
        st.active.retain(|a| *a != id);
        touch.notes.push(reason);
    }

    /// Create orders (parent + first slice) for an intent whose release conditions hold.
    async fn start_working(&self, st: &mut State, id: Id, now: Timestamp, touch: &mut Touch) {
        let Some(rec) = st.intents.get(&id) else {
            return;
        };
        let Some(route) = rec.route else { return };
        let intent = rec.intent.clone();
        let Some(asset) = self.universe.get(&intent.symbol) else {
            return Self::reject_record(
                st,
                id,
                ExecStatus::Rejected,
                "unknown symbol".into(),
                touch,
            );
        };
        let notional = to_base(
            self.md.as_ref(),
            intent.quantity * intent.reference_price,
            &asset.currency,
            self.universe.base_currency(),
        )
        .filter(|v| valid_price(*v));
        let Some(notional) = notional else {
            let reason = format!(
                "no valid FX rate {}->{}",
                asset.currency,
                self.universe.base_currency()
            );
            return Self::reject_record(st, id, ExecStatus::Rejected, reason, touch);
        };
        let (order_type, limit) = Self::order_params(&intent, route.venue);
        if route.venue == Venue::Tefas && intent.limit_price.is_some() {
            touch.notes.push(
                "intent limit not applicable to TEFAS NAV pricing; sent as market (NAV) order"
                    .to_string(),
            );
        }
        let twap = intent.urgency == Urgency::Normal
            && route.venue != Venue::Tefas
            && self.cfg.twap_slices >= 2
            && notional > self.cfg.twap_threshold;
        let slices = if twap {
            plan_slices(intent.quantity, self.cfg.twap_slices, asset)
        } else {
            vec![intent.quantity]
        };

        let mut parent = None;
        if slices.len() > 1 {
            let mut p = self.new_order(
                &intent,
                route,
                intent.quantity,
                order_type,
                limit,
                "parent".to_string(),
                None,
                now,
            );
            p.status = OrderStatus::Submitted; // New -> Submitted: it is "working" as soon as slices start
            let pid = p.id;
            st.orders.insert(
                pid,
                OrderEntry {
                    order: p,
                    adapter: route.adapter,
                    applied_fills: 0,
                    is_parent: true,
                },
            );
            touch.order(pid);
            touch.notes.push(format!(
                "TWAP: {} slices every {}s",
                slices.len(),
                self.cfg.twap_interval_secs
            ));
            parent = Some(pid);
        }
        if let Some(rec) = st.intents.get_mut(&id) {
            rec.phase = Phase::Working;
            rec.release_at = None;
            rec.parent = parent;
            rec.slices = slices;
            rec.next_slice = 0;
        }
        self.release_next_slice(st, id, now, touch).await;
    }

    #[allow(clippy::too_many_arguments)]
    fn new_order(
        &self,
        intent: &OrderIntent,
        route: Route,
        qty: f64,
        order_type: OrderType,
        limit: Option<f64>,
        suffix: String,
        parent: Option<Id>,
        now: Timestamp,
    ) -> Order {
        Order {
            id: new_id(),
            intent_id: intent.id,
            client_order_id: format!("{}-{}", intent.id, suffix),
            broker: self.adapters[route.adapter].name().to_string(),
            venue: route.venue,
            symbol: intent.symbol.clone(),
            side: intent.side,
            quantity: qty,
            order_type,
            limit_price: limit,
            status: OrderStatus::New,
            filled_qty: 0.0,
            avg_fill_price: None,
            created_at: now,
            updated_at: now,
            reject_reason: None,
            parent_order_id: parent,
        }
    }

    /// Create and place the next planned slice (or the single order).
    async fn release_next_slice(&self, st: &mut State, id: Id, now: Timestamp, touch: &mut Touch) {
        let Some(rec) = st.intents.get_mut(&id) else {
            return;
        };
        let Some(route) = rec.route else { return };
        let Some(&qty) = rec.slices.get(rec.next_slice) else {
            return;
        };
        let n = rec.next_slice;
        rec.next_slice += 1;
        rec.next_slice_at = (rec.next_slice < rec.slices.len()).then(|| {
            now + Duration::seconds(self.cfg.twap_interval_secs.min(i64::MAX as u64) as i64)
        });
        let intent = rec.intent.clone();
        let parent = rec.parent;
        let (order_type, limit) = Self::order_params(&intent, route.venue);
        let order = self.new_order(
            &intent,
            route,
            qty,
            order_type,
            limit,
            n.to_string(),
            parent,
            now,
        );
        let oid = order.id;
        st.orders.insert(
            oid,
            OrderEntry {
                order,
                adapter: route.adapter,
                applied_fills: 0,
                is_parent: false,
            },
        );
        if let Some(rec) = st.intents.get_mut(&id) {
            rec.orders.push(oid);
        }
        self.place_order(st, oid, now, touch).await;
        // Fail closed: a rejected or failed slice stops the remaining slices.
        let rejected = st
            .orders
            .get(&oid)
            .is_some_and(|e| e.order.status == OrderStatus::Rejected);
        if rejected {
            if let Some(rec) = st.intents.get_mut(&id) {
                if rec.next_slice < rec.slices.len() {
                    touch
                        .notes
                        .push(format!("slice {n} rejected; remaining slices cancelled"));
                }
                rec.next_slice = rec.slices.len();
            }
        }
    }

    /// Send one order to its adapter with retries, then book the acknowledgement.
    async fn place_order(&self, st: &mut State, oid: Id, now: Timestamp, touch: &mut Touch) {
        let Some(entry) = st.orders.get(&oid) else {
            return;
        };
        let (order, adapter) = (
            entry.order.clone(),
            Arc::clone(&self.adapters[entry.adapter]),
        );
        touch.order(oid);
        let mut attempt: u32 = 0;
        let result = loop {
            match adapter.place(&order).await {
                Ok(ack) => break Ok(ack),
                Err(e) if attempt >= self.cfg.max_retries => break Err(e.to_string()),
                Err(e) => {
                    attempt += 1;
                    tracing::warn!(order = %order.client_order_id, attempt, error = %e, "broker place failed; retrying");
                    if self.cfg.retry_backoff_ms > 0 {
                        let ms = self
                            .cfg
                            .retry_backoff_ms
                            .saturating_mul(1u64 << (attempt - 1).min(10))
                            .min(30_000);
                        tokio::time::sleep(StdDuration::from_millis(ms)).await;
                    }
                }
            }
        };
        match result {
            Ok(ack) => self.apply_ack(st, oid, ack, now, touch),
            Err(msg) => {
                let reason = format!("broker error after {} attempts: {msg}", attempt + 1);
                tracing::error!(order = %order.client_order_id, %reason, "order failed");
                if let Some(e) = st.orders.get_mut(&oid) {
                    e.order.reject_reason = Some(reason.clone());
                    if let Err(err) = Self::advance(&mut e.order, OrderStatus::Rejected, now) {
                        tracing::error!(%err, "state machine");
                    }
                }
                if let Some(rec) = st.intents.get_mut(&order.intent_id) {
                    rec.failure = Some(reason.clone());
                }
                touch.notes.push(reason);
            }
        }
    }

    /// Move an order to `target` through the transition table (inserting the implicit
    /// `New -> Submitted` hop when the broker answered with a later state).
    fn advance(
        order: &mut Order,
        target: OrderStatus,
        now: Timestamp,
    ) -> Result<(), IllegalTransition> {
        if order.status == target && target != OrderStatus::PartiallyFilled {
            return Ok(());
        }
        if order.status == OrderStatus::New
            && !matches!(
                target,
                OrderStatus::Submitted
                    | OrderStatus::Cancelled
                    | OrderStatus::Rejected
                    | OrderStatus::Expired
            )
        {
            order.status = transition(order.status, OrderStatus::Submitted)?;
        }
        order.status = transition(order.status, target)?;
        order.updated_at = now;
        Ok(())
    }

    /// Book a broker acknowledgement: new fills first, then the status change.
    fn apply_ack(
        &self,
        st: &mut State,
        oid: Id,
        ack: BrokerAck,
        now: Timestamp,
        touch: &mut Touch,
    ) {
        let Some(entry) = st.orders.get(&oid) else {
            return;
        };
        let skip = entry.applied_fills;
        let intent_id = entry.order.intent_id;
        let mut booked = 0usize;
        let mut bad: Option<String> = None;
        for bf in ack.fills.iter().skip(skip) {
            match self.book_fill(st, oid, bf) {
                Ok(fill) => {
                    touch.fills.push(fill);
                    booked += 1;
                }
                Err(reason) => {
                    bad = Some(reason);
                    break;
                }
            }
        }
        let expired = st.intents.get(&intent_id).is_some_and(|r| r.expired);
        let Some(entry) = st.orders.get_mut(&oid) else {
            return;
        };
        let (filled, qty) = (entry.order.filled_qty, entry.order.quantity);
        let target = if let Some(reason) = bad {
            tracing::error!(order = %entry.order.client_order_id, %reason, "invalid broker fill not booked; order rejected");
            entry.order.reject_reason = Some(format!("invalid fill: {reason}"));
            touch.notes.push(format!("invalid fill rejected: {reason}"));
            if filled > 0.0 {
                OrderStatus::Cancelled
            } else {
                OrderStatus::Rejected
            }
        } else if filled >= qty * (1.0 - FILL_EPS) {
            OrderStatus::Filled
        } else {
            let open = if filled > 0.0 {
                OrderStatus::PartiallyFilled
            } else {
                OrderStatus::Submitted
            };
            match ack.status {
                OrderStatus::Cancelled if expired => OrderStatus::Expired,
                OrderStatus::Cancelled => OrderStatus::Cancelled,
                OrderStatus::Expired => OrderStatus::Expired,
                OrderStatus::Rejected if filled > 0.0 => OrderStatus::Cancelled,
                OrderStatus::Rejected => OrderStatus::Rejected,
                OrderStatus::Filled => {
                    tracing::warn!(order = %entry.order.client_order_id, "broker says Filled but fills do not add up");
                    open
                }
                _ => open,
            }
        };
        if entry.order.reject_reason.is_none() {
            entry.order.reject_reason = ack.reject_reason.clone();
        }
        if target != entry.order.status || booked > 0 {
            match Self::advance(&mut entry.order, target, now) {
                Ok(()) => touch.order(oid),
                Err(e) => {
                    tracing::error!(error = %e, order = %entry.order.client_order_id, "illegal transition ignored");
                    touch.notes.push(e.to_string());
                }
            }
        }
    }

    /// Validate a broker fill and book it in the ledger and on the order.
    fn book_fill(&self, st: &mut State, oid: Id, bf: &BrokerFill) -> Result<Fill, String> {
        let entry = st.orders.get(&oid).ok_or("unknown order")?;
        let o = &entry.order;
        if !valid_price(bf.price) {
            return Err(format!("price {}", bf.price));
        }
        if !bf.quantity.is_finite() || bf.quantity <= 0.0 {
            return Err(format!("quantity {}", bf.quantity));
        }
        if !bf.fee.is_finite() || bf.fee < 0.0 {
            return Err(format!("fee {}", bf.fee));
        }
        if bf.quantity > (o.quantity - o.filled_qty) * (1.0 + FILL_EPS) + FILL_EPS {
            return Err(format!(
                "quantity {} exceeds remaining {}",
                bf.quantity,
                o.quantity - o.filled_qty
            ));
        }
        let ccy = self
            .universe
            .get(&o.symbol)
            .map_or(self.universe.base_currency(), |a| a.currency.as_str());
        let fx = to_base(self.md.as_ref(), 1.0, ccy, self.universe.base_currency())
            .filter(|v| valid_price(*v))
            .ok_or_else(|| format!("no FX rate {ccy}->{}", self.universe.base_currency()))?;
        let event_id = st.intents.get(&o.intent_id).and_then(|r| r.intent.event_id);
        let fill = Fill {
            id: new_id(),
            order_id: o.id,
            intent_id: o.intent_id,
            event_id,
            symbol: o.symbol.clone(),
            side: o.side,
            quantity: bf.quantity,
            price: bf.price,
            fee: bf.fee,
            at: bf.at,
            broker: o.broker.clone(),
        };
        st.ledger.apply_fill(&fill, fx).map_err(|e| e.to_string())?;
        if let Some(entry) = st.orders.get_mut(&oid) {
            let prev = entry.order.filled_qty;
            let prev_avg = entry.order.avg_fill_price.unwrap_or(0.0);
            let total = prev + bf.quantity;
            entry.order.avg_fill_price = Some((prev * prev_avg + bf.quantity * bf.price) / total);
            entry.order.filled_qty = total;
            entry.applied_fills += 1;
        }
        if let Some(rec) = st.intents.get_mut(&fill.intent_id) {
            rec.filled_qty += bf.quantity;
        }
        Ok(fill)
    }

    // ---------------------------------------------------------------- rotate dependency

    /// Release a waiting Rotate once every Reduce of its decision has resolved: scale it by the
    /// filled fraction of the Reduce notional, or reject it if nothing filled.
    async fn resolve_rotate(&self, st: &mut State, id: Id, now: Timestamp, touch: &mut Touch) {
        let Some(rec) = st.intents.get(&id) else {
            return;
        };
        if rec.phase != Phase::Waiting {
            return;
        }
        let (decision, symbol, orig_qty) = (
            rec.intent.decision_id,
            rec.intent.symbol.clone(),
            rec.intent.quantity,
        );
        let window = rec.waiting_window.unwrap_or_else(Duration::zero);
        let (mut total, mut filled) = (0.0, 0.0);
        for r in st.intents.values() {
            if r.intent.id == id
                || r.intent.decision_id != decision
                || r.intent.kind != IntentKind::Reduce
            {
                continue;
            }
            if r.phase != Phase::Finished {
                return; // still unresolved
            }
            total += r.intent.quantity * r.intent.reference_price;
            filled += r.filled_qty * r.intent.reference_price;
        }
        let ratio = filled / total;
        let fraction = if total > 0.0 && ratio.is_finite() {
            ratio.min(1.0)
        } else {
            0.0
        };
        let qty = self
            .universe
            .get(&symbol)
            .map_or(0.0, |a| a.round_qty(orig_qty * fraction));
        if fraction <= 0.0 || qty <= 0.0 {
            return Self::reject_record(
                st,
                id,
                ExecStatus::Rejected,
                "parent reduction did not fill".to_string(),
                touch,
            );
        }
        if let Some(rec) = st.intents.get_mut(&id) {
            rec.intent.quantity = qty;
            rec.intent.expires_at = now + window;
            rec.phase = Phase::Scheduled;
        }
        touch.notes.push(format!(
            "parent reduction filled {:.1}% of notional; rotate quantity scaled {orig_qty} -> {qty}",
            fraction * 100.0
        ));
        self.admit_record(st, id, now, touch).await;
    }

    /// Scheduling tail for an intent that already has a record (used after a rotate resolves).
    async fn admit_record(&self, st: &mut State, id: Id, now: Timestamp, touch: &mut Touch) {
        let Some(rec) = st.intents.get(&id) else {
            return;
        };
        let Some(route) = rec.route else { return };
        let (not_before, expires_at) = (rec.intent.not_before, rec.intent.expires_at);
        let earliest = not_before.map_or(now, |nb| nb.max(now));
        let release = self.calendar.next_open(route.venue, earliest);
        if release >= expires_at {
            return Self::reject_record(
                st,
                id,
                ExecStatus::Expired,
                format!("cannot execute before expiry (earliest {release})"),
                touch,
            );
        }
        if release > now {
            if let Some(rec) = st.intents.get_mut(&id) {
                rec.release_at = Some(release);
            }
            touch.notes.push(format!("scheduled until {release}"));
        } else {
            self.start_working(st, id, now, touch).await;
            self.settle(st, id, now, touch);
        }
    }

    // ---------------------------------------------------------------- tick

    async fn process_intent(
        &self,
        st: &mut State,
        id: Id,
        now: Timestamp,
    ) -> Option<ExecutionReport> {
        let mut touch = Touch::default();
        let (expires_at, phase_before) = {
            let rec = st.intents.get(&id)?;
            (rec.intent.expires_at, rec.phase)
        };
        match phase_before {
            Phase::Finished => return None,
            Phase::Waiting => {
                self.resolve_rotate(st, id, now, &mut touch).await;
                let phase_after = st.intents.get(&id).map(|r| r.phase)?;
                return (touch.changed() || phase_before != phase_after)
                    .then(|| Self::report(st, id, now, touch));
            }
            _ => {}
        }
        // Poll first so a fill that raced with expiry is booked rather than cancelled.
        self.poll_pending(st, id, now, &mut touch).await;
        if expires_at <= now {
            self.expire_intent(st, id, now, &mut touch).await;
        } else {
            self.release_if_due(st, id, now, &mut touch).await;
        }
        self.settle(st, id, now, &mut touch);
        let phase_after = st.intents.get(&id).map(|r| r.phase)?;
        (touch.changed() || phase_before != phase_after).then(|| Self::report(st, id, now, touch))
    }

    /// Scheduled release and TWAP slice release.
    async fn release_if_due(&self, st: &mut State, id: Id, now: Timestamp, touch: &mut Touch) {
        let Some(rec) = st.intents.get(&id) else {
            return;
        };
        let Some(route) = rec.route else { return };
        match rec.phase {
            Phase::Scheduled if rec.release_at.is_some_and(|t| t <= now) => {
                // If the venue is still closed (calendar edge cases) simply re-check on the next tick.
                if self.calendar.is_open(route.venue, now) {
                    self.start_working(st, id, now, touch).await;
                }
            }
            Phase::Working
                if rec.next_slice < rec.slices.len()
                    && rec.next_slice_at.is_some_and(|t| t <= now)
                    && self.calendar.is_open(route.venue, now) =>
            {
                self.release_next_slice(st, id, now, touch).await;
            }
            _ => {}
        }
    }

    /// Poll orders still open at the broker (resting limits, TEFAS NAV fills).
    async fn poll_pending(&self, st: &mut State, id: Id, now: Timestamp, touch: &mut Touch) {
        let pending = self.open_children(st, id);
        for (oid, cid, ai) in pending {
            match self.adapters[ai].poll_order(&cid).await {
                Ok(ack) => self.apply_ack(st, oid, ack, now, touch),
                Err(e) => {
                    tracing::warn!(order = %cid, error = %e, "poll_order failed; will retry next tick")
                }
            }
        }
    }

    fn open_children(&self, st: &State, id: Id) -> Vec<(Id, String, usize)> {
        let Some(rec) = st.intents.get(&id) else {
            return Vec::new();
        };
        rec.orders
            .iter()
            .filter_map(|oid| st.orders.get(oid))
            .filter(|e| {
                matches!(
                    e.order.status,
                    OrderStatus::Submitted | OrderStatus::PartiallyFilled
                )
            })
            .map(|e| (e.order.id, e.order.client_order_id.clone(), e.adapter))
            .collect()
    }

    /// Cancel everything still working. A failed cancel leaves the intent open for the next tick.
    /// TEFAS orders are exempt: once accepted they are committed to the next NAV (a fund order
    /// placed on Friday legitimately fills on Monday, past a 24 h intent TTL).
    async fn expire_intent(&self, st: &mut State, id: Id, now: Timestamp, touch: &mut Touch) {
        // Once the broker holds a TEFAS order the intent never expires on its own: its status
        // follows the order.
        let committed = st.intents.get(&id).is_some_and(|r| {
            r.route.is_some_and(|rt| rt.venue == Venue::Tefas) && !r.orders.is_empty()
        });
        if committed {
            return;
        }
        if let Some(rec) = st.intents.get_mut(&id) {
            if !rec.expired {
                rec.expired = true;
                touch.notes.push("intent expired".to_string());
            }
            rec.phase = Phase::Working;
            rec.next_slice = rec.slices.len();
        }
        let tefas = Some(Venue::Tefas);
        let route_venue = st.intents.get(&id).and_then(|r| r.route).map(|r| r.venue);
        if route_venue == tefas {
            return;
        }
        for (oid, cid, ai) in self.open_children(st, id) {
            let adapter = Arc::clone(&self.adapters[ai]);
            match adapter.cancel(&cid).await {
                Ok(()) => match adapter.poll_order(&cid).await {
                    Ok(ack) => self.apply_ack(st, oid, ack, now, touch),
                    Err(e) => {
                        tracing::warn!(order = %cid, error = %e, "poll after cancel failed; marking expired");
                        if let Some(entry) = st.orders.get_mut(&oid) {
                            if Self::advance(&mut entry.order, OrderStatus::Expired, now).is_ok() {
                                touch.order(oid);
                            }
                        }
                    }
                },
                Err(e) => {
                    tracing::error!(order = %cid, error = %e, "cancel failed; will retry next tick");
                    touch.notes.push(format!("cancel failed for {cid}: {e}"));
                }
            }
        }
    }

    /// Update the TWAP parent and finish the intent when nothing is left to do.
    fn settle(&self, st: &mut State, id: Id, now: Timestamp, touch: &mut Touch) {
        let Some(rec) = st.intents.get(&id) else {
            return;
        };
        let done = rec.phase == Phase::Working
            && rec.next_slice >= rec.slices.len()
            && rec.orders.iter().all(|o| {
                st.orders
                    .get(o)
                    .is_none_or(|e| e.order.status.is_terminal())
            });
        self.sync_parent(st, id, now, touch, done);
        if !done {
            return;
        }
        let Some(rec) = st.intents.get_mut(&id) else {
            return;
        };
        let qty = rec.intent.quantity;
        let outcome = if let Some(f) = &rec.failure {
            touch.notes.push(format!("failed: {f}"));
            if rec.filled_qty > 0.0 {
                ExecStatus::Partial
            } else {
                ExecStatus::Failed
            }
        } else if rec.filled_qty >= qty * (1.0 - FILL_EPS) {
            ExecStatus::Completed
        } else if rec.filled_qty > 0.0 {
            ExecStatus::Partial
        } else if rec.expired {
            ExecStatus::Expired
        } else {
            ExecStatus::Rejected
        };
        rec.phase = Phase::Finished;
        rec.outcome = Some(outcome);
        let reasons: Vec<String> = rec
            .orders
            .iter()
            .filter_map(|o| st.orders.get(o))
            .filter_map(|e| e.order.reject_reason.clone())
            .collect();
        if let Some(r) = reasons.first() {
            if !touch.notes.iter().any(|n| n.contains(r.as_str())) {
                touch.notes.push(r.clone());
            }
        }
        st.active.retain(|a| *a != id);
    }

    /// Aggregate child fills into the TWAP parent; on `finish` move it to its terminal state.
    fn sync_parent(&self, st: &mut State, id: Id, now: Timestamp, touch: &mut Touch, finish: bool) {
        let Some(rec) = st.intents.get(&id) else {
            return;
        };
        let Some(pid) = rec.parent else { return };
        let expired = rec.expired;
        let (mut filled, mut notional, mut any_rejected) = (0.0, 0.0, false);
        for e in rec.orders.iter().filter_map(|o| st.orders.get(o)) {
            filled += e.order.filled_qty;
            notional += e.order.filled_qty * e.order.avg_fill_price.unwrap_or(0.0);
            any_rejected |= e.order.status == OrderStatus::Rejected;
        }
        let Some(p) = st.orders.get_mut(&pid) else {
            return;
        };
        if p.order.status.is_terminal() {
            return;
        }
        let complete = filled >= p.order.quantity * (1.0 - FILL_EPS);
        let target = if complete {
            OrderStatus::Filled
        } else if finish {
            if expired {
                OrderStatus::Expired
            } else if filled > 0.0 || !any_rejected {
                OrderStatus::Cancelled
            } else {
                OrderStatus::Rejected
            }
        } else if filled > 0.0 {
            OrderStatus::PartiallyFilled
        } else {
            return;
        };
        let changed = (filled - p.order.filled_qty).abs() > 0.0 || target != p.order.status;
        p.order.filled_qty = filled;
        p.order.avg_fill_price = (filled > 0.0).then(|| notional / filled);
        if changed {
            match Self::advance(&mut p.order, target, now) {
                Ok(()) => touch.order(pid),
                Err(e) => tracing::error!(error = %e, "parent order transition"),
            }
        }
    }

    fn report(st: &State, id: Id, now: Timestamp, touch: Touch) -> ExecutionReport {
        let status = st
            .intents
            .get(&id)
            .map_or(ExecStatus::Failed, IntentRecord::status);
        let orders = touch
            .orders
            .iter()
            .filter_map(|o| st.orders.get(o))
            .map(|e| e.order.clone())
            .collect();
        let detail = if touch.notes.is_empty() {
            format!("{status:?}")
        } else {
            touch.notes.join("; ")
        };
        ExecutionReport {
            intent_id: id,
            at: now,
            status,
            orders,
            fills: touch.fills,
            detail,
        }
    }

    // ---------------------------------------------------------------- reconcile

    async fn reconcile_locked(&self, st: &State) -> ReconcileReport {
        let at = self.clock.now();
        let mut broker_qty: BTreeMap<String, f64> = BTreeMap::new();
        let mut broker_cash = 0.0;
        let mut problems: Vec<String> = Vec::new();
        for a in &self.adapters {
            match a.positions().await {
                Ok(ps) => {
                    for p in ps {
                        *broker_qty.entry(p.symbol).or_insert(0.0) += p.quantity;
                    }
                }
                Err(e) => problems.push(format!("{}: positions() failed: {e}", a.name())),
            }
            match a.cash().await {
                Ok(c) => broker_cash += c,
                Err(e) => problems.push(format!("{}: cash() failed: {e}", a.name())),
            }
        }
        let mut symbols: Vec<String> = broker_qty.keys().cloned().collect();
        symbols.extend(st.ledger.positions().map(|(s, _)| s.clone()));
        symbols.sort();
        symbols.dedup();
        let mut mismatches = Vec::new();
        for symbol in symbols {
            let ledger_qty = st.ledger.position(&symbol).map_or(0.0, |p| p.quantity);
            let broker = broker_qty.get(&symbol).copied().unwrap_or(0.0);
            let diff = (ledger_qty - broker).abs();
            if diff.is_nan() || diff > self.cfg.qty_tolerance {
                mismatches.push(PositionMismatch {
                    symbol,
                    ledger_qty,
                    broker_qty: broker,
                });
            }
        }
        let cash_ok = (st.ledger.cash() - broker_cash).abs() <= self.cfg.cash_tolerance;
        if !cash_ok && problems.is_empty() {
            problems.push(format!(
                "cash mismatch: ledger {} vs broker {}",
                st.ledger.cash(),
                broker_cash
            ));
        }
        let ok = problems.is_empty() && mismatches.is_empty() && cash_ok;
        let detail = if ok {
            "ledger matches broker".to_string()
        } else {
            let mut parts = problems;
            if !mismatches.is_empty() {
                parts.push(format!("{} position mismatch(es)", mismatches.len()));
            }
            parts.join("; ")
        };
        if !ok {
            tracing::error!(%detail, "reconciliation failed");
        }
        ReconcileReport {
            at,
            ok,
            mismatches,
            detail,
        }
    }
}

#[async_trait]
impl Executor for ExecutionEngine {
    async fn submit(&self, intent: OrderIntent) -> anyhow::Result<ExecutionReport> {
        let mut st = self.state.lock().await;
        Ok(self.submit_locked(&mut st, intent).await)
    }

    async fn on_tick(&self) -> anyhow::Result<Vec<ExecutionReport>> {
        let mut st = self.state.lock().await;
        let now = self.clock.now();
        let ids = st.active.clone();
        let mut reports = Vec::new();
        for id in ids {
            if let Some(r) = self.process_intent(&mut st, id, now).await {
                reports.push(r);
            }
        }
        Ok(reports)
    }

    async fn snapshot(&self) -> PortfolioSnapshot {
        let mut st = self.state.lock().await;
        let open_orders = st
            .orders
            .values()
            .filter(|e| !e.is_parent && !e.order.status.is_terminal())
            .count()
            + st.intents
                .values()
                .filter(|r| matches!(r.phase, Phase::Scheduled | Phase::Waiting))
                .count();
        let at = self.clock.now();
        st.ledger.snapshot(
            at,
            self.md.as_ref(),
            &self.universe,
            u32::try_from(open_orders).unwrap_or(u32::MAX),
        )
    }

    async fn pending(&self) -> Vec<PendingIntent> {
        let st = self.state.lock().await;
        let mut out: Vec<PendingIntent> = st
            .intents
            .values()
            .filter_map(|r| {
                let stage = match r.phase {
                    Phase::Finished => return None,
                    Phase::Waiting => PendingStage::WaitingForSale,
                    Phase::Scheduled => PendingStage::Scheduled,
                    Phase::Working => PendingStage::Working,
                };
                let mut intent = r.intent.clone();
                let remaining = self
                    .universe
                    .get(&intent.symbol)
                    .map_or(0.0, |a| a.round_qty(intent.quantity - r.filled_qty));
                if remaining <= 0.0 {
                    return None;
                }
                intent.quantity = remaining;
                Some(PendingIntent {
                    intent,
                    stage,
                    release_at: r.release_at,
                    filled_qty: r.filled_qty,
                })
            })
            .collect();
        out.sort_by_key(|p| (p.intent.created_at, p.intent.id));
        out
    }

    async fn reconcile(&self) -> anyhow::Result<ReconcileReport> {
        let st = self.state.lock().await;
        Ok(self.reconcile_locked(&st).await)
    }
}
