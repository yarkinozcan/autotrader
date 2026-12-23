//! [`PaperBroker`]: a deterministic simulated broker.
//!
//! Fill model: buys fill at the ask (sells at the bid), or at last/mid +/- `half_spread_bps` when the
//! quote has no bid/ask, then adverse `slippage_bps` (plus `urgent_extra_slippage_bps` for IOC orders,
//! the engine's urgent order type). Fees are `fee_bps` of base-currency notional. Fills are always
//! complete (no partial fills) and need an open venue, a fresh quote and enough cash/position
//! (no shorting, no leverage).
//!
//! * Market: fills immediately or is rejected.
//! * IOC: fills immediately if the price is within the limit, else `Cancelled`.
//! * Limit: fills if marketable, otherwise rests as `Submitted` and is re-evaluated on every `poll_order`.
//! * TEFAS: accepted as `Submitted`; filled by `poll_order` once the next NAV is available (the next
//!   business day after the order's trading day) at the quote then, without spread or slippage.
//!   A limit that is violated by that NAV cancels the order.
//!
//! `BrokerAck::fills` is cumulative: every call returns all fills of the order so far.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard};

use async_trait::async_trait;
use at_core::{
    to_base, AssetUniverse, BrokerAck, BrokerAdapter, BrokerFill, BrokerPosition, Clock,
    MarketCalendar, MarketData, Order, OrderStatus, OrderType, Side, Timestamp, Venue,
};
use chrono::Duration;

use crate::config::PaperConfig;
use crate::valid_price;

const DUST: f64 = 1e-9;

#[derive(Debug, Clone)]
struct PaperOrder {
    broker_order_id: String,
    request: Order,
    status: OrderStatus,
    fills: Vec<BrokerFill>,
    reject_reason: Option<String>,
    /// TEFAS: earliest time the NAV for this order is available.
    nav_available_at: Option<Timestamp>,
    /// When the order reached the broker (delayed venues fill only on quotes after this).
    placed_at: Timestamp,
}

impl PaperOrder {
    fn ack(&self) -> BrokerAck {
        BrokerAck {
            broker_order_id: self.broker_order_id.clone(),
            status: self.status,
            fills: self.fills.clone(),
            reject_reason: self.reject_reason.clone(),
        }
    }
}

#[derive(Debug)]
struct PaperState {
    cash: f64,
    positions: BTreeMap<String, f64>,
    orders: BTreeMap<String, PaperOrder>,
    fail_remaining: u32,
    place_attempts: u64,
    next_seq: u64,
}

/// Why an order cannot fill right now.
enum Blocked {
    /// Wait and retry on the next poll (resting limit, TEFAS NAV not ready, closed venue).
    Wait(String),
    /// Reject for good.
    Reject(String),
}

/// Simulated broker. `is_live()` is always false.
pub struct PaperBroker {
    cfg: PaperConfig,
    universe: Arc<AssetUniverse>,
    md: Arc<dyn MarketData>,
    calendar: Arc<dyn MarketCalendar>,
    clock: Arc<dyn Clock>,
    state: Mutex<PaperState>,
}

impl PaperBroker {
    /// New broker with `cfg.starting_cash` and no positions.
    pub fn new(
        cfg: PaperConfig,
        universe: Arc<AssetUniverse>,
        md: Arc<dyn MarketData>,
        calendar: Arc<dyn MarketCalendar>,
        clock: Arc<dyn Clock>,
    ) -> Self {
        let state = PaperState {
            cash: cfg.starting_cash,
            positions: BTreeMap::new(),
            orders: BTreeMap::new(),
            fail_remaining: 0,
            place_attempts: 0,
            next_seq: 1,
        };
        PaperBroker {
            cfg,
            universe,
            md,
            calendar,
            clock,
            state: Mutex::new(state),
        }
    }

    fn lock(&self) -> MutexGuard<'_, PaperState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Make the next `n` `place` calls return an error (deterministic failure injection).
    pub fn fail_next(&self, n: u32) {
        self.lock().fail_remaining = n;
    }

    /// Total `place` calls received, including injected failures and idempotent repeats.
    pub fn place_attempts(&self) -> u64 {
        self.lock().place_attempts
    }

    /// Current cash (synchronous accessor for tests and tooling).
    pub fn cash_now(&self) -> f64 {
        self.lock().cash
    }

    /// Current quantity held in `symbol`.
    pub fn position_qty(&self, symbol: &str) -> f64 {
        self.lock().positions.get(symbol).copied().unwrap_or(0.0)
    }

    /// Restore cash and holdings from a saved portfolio (open orders are not restored).
    pub fn restore(&self, cash: f64, positions: &[(String, f64)]) {
        let mut st = self.lock();
        st.cash = cash;
        st.positions = positions
            .iter()
            .filter(|(_, q)| *q != 0.0)
            .cloned()
            .collect();
    }

    /// Test hook: overwrite the broker's cash, e.g. to provoke a reconciliation mismatch.
    pub fn force_cash(&self, cash: f64) {
        self.lock().cash = cash;
    }

    /// Test hook: overwrite a position, e.g. to provoke a reconciliation mismatch.
    pub fn force_position(&self, symbol: &str, qty: f64) {
        self.lock().positions.insert(symbol.to_string(), qty);
    }

    /// Price an order would fill at right now, or why it cannot.
    fn exec_price(
        &self,
        req: &Order,
        placed_at: Timestamp,
        now: Timestamp,
    ) -> Result<f64, Blocked> {
        let tefas = req.venue == Venue::Tefas;
        let delayed = self.cfg.delayed_venues.contains(&req.venue);
        let wait_or_reject = |msg: &str| {
            if req.order_type == OrderType::Limit || tefas {
                Blocked::Wait(msg.to_string())
            } else {
                Blocked::Reject(msg.to_string())
            }
        };
        if delayed {
            // A delayed feed: wait (whatever the order type) for a price from after the order.
            let quote = self
                .md
                .quote(&req.symbol)
                .ok_or_else(|| Blocked::Wait("no quote".into()))?;
            if quote.at < placed_at {
                return Err(Blocked::Wait(
                    "waiting for a delayed price newer than the order".into(),
                ));
            }
            if !self.calendar.is_open(req.venue, quote.at) {
                return Err(wait_or_reject("venue closed"));
            }
        } else if !tefas && !self.calendar.is_open(req.venue, now) {
            return Err(wait_or_reject("venue closed"));
        }
        let quote = self
            .md
            .quote(&req.symbol)
            .ok_or_else(|| wait_or_reject("no quote"))?;
        if !tefas && now - quote.at > Duration::seconds(self.cfg.max_quote_age_for(req.venue)) {
            return Err(wait_or_reject("stale quote"));
        }
        let px = if tefas {
            quote.mid()
        } else {
            let half = self.cfg.half_spread_bps / 1e4;
            let side = req.side;
            let base = match (quote.bid, quote.ask) {
                (Some(b), Some(a)) if valid_price(b) && valid_price(a) => match side {
                    Side::Buy => a,
                    Side::Sell => b,
                },
                _ => quote.mid() * (1.0 + side.sign() * half),
            };
            let mut slip_bps = self.cfg.slippage_bps;
            if req.order_type == OrderType::Ioc {
                slip_bps += self.cfg.urgent_extra_slippage_bps;
            }
            base * (1.0 + side.sign() * slip_bps / 1e4)
        };
        if valid_price(px) {
            Ok(px)
        } else {
            Err(Blocked::Reject(format!("invalid quote price {px}")))
        }
    }

    /// Try to fill a `Submitted` order; mutates cash/positions on success.
    fn evaluate(&self, st: &mut PaperState, po: &mut PaperOrder, now: Timestamp) {
        if po.status != OrderStatus::Submitted {
            return;
        }
        if po.nav_available_at.is_some_and(|t| now < t) {
            return;
        }
        let req = po.request.clone();
        let px = match self.exec_price(&req, po.placed_at, now) {
            Ok(px) => px,
            Err(Blocked::Wait(why)) => {
                tracing::debug!(order = %req.client_order_id, %why, "paper order waiting");
                return;
            }
            Err(Blocked::Reject(why)) => return Self::finish(po, OrderStatus::Rejected, Some(why)),
        };
        if let Some(limit) = req.limit_price {
            let ok = match req.side {
                Side::Buy => px <= limit * (1.0 + 1e-12),
                Side::Sell => px >= limit * (1.0 - 1e-12),
            };
            if !ok {
                match (req.order_type, req.venue) {
                    (OrderType::Ioc, _) | (_, Venue::Tefas) => {
                        return Self::finish(
                            po,
                            OrderStatus::Cancelled,
                            Some("limit not marketable".into()),
                        )
                    }
                    _ => return, // resting limit
                }
            }
        }
        let Some(asset) = self.universe.get(&req.symbol) else {
            return Self::finish(po, OrderStatus::Rejected, Some("unknown symbol".into()));
        };
        let fx = match to_base(
            self.md.as_ref(),
            1.0,
            &asset.currency,
            self.universe.base_currency(),
        ) {
            Some(fx) if valid_price(fx) => fx,
            _ => return Self::finish(po, OrderStatus::Rejected, Some("no fx rate".into())),
        };
        let notional = req.quantity * px * fx;
        let fee = notional * self.cfg.fee_bps_for(req.venue) / 1e4;
        match req.side {
            Side::Buy => {
                if st.cash + DUST < notional + fee {
                    return Self::finish(
                        po,
                        OrderStatus::Rejected,
                        Some("insufficient cash".into()),
                    );
                }
                st.cash -= notional + fee;
            }
            Side::Sell => {
                let held = st.positions.get(&req.symbol).copied().unwrap_or(0.0);
                if held + DUST < req.quantity {
                    return Self::finish(
                        po,
                        OrderStatus::Rejected,
                        Some("insufficient position".into()),
                    );
                }
                st.cash += notional - fee;
            }
        }
        let e = st.positions.entry(req.symbol.clone()).or_insert(0.0);
        *e += req.side.sign() * req.quantity;
        if e.abs() < DUST {
            st.positions.remove(&req.symbol);
        }
        po.fills.push(BrokerFill {
            quantity: req.quantity,
            price: px,
            fee,
            at: now,
        });
        po.status = OrderStatus::Filled;
    }

    fn finish(po: &mut PaperOrder, status: OrderStatus, reason: Option<String>) {
        po.status = status;
        po.reject_reason = reason;
    }

    /// Static request validation; `Err` carries the rejection reason.
    fn validate(&self, order: &Order) -> Result<(), String> {
        let asset = self.universe.get(&order.symbol).ok_or("unknown symbol")?;
        if !asset.tradeable {
            return Err("asset not tradeable".into());
        }
        if !order.quantity.is_finite() || order.quantity <= 0.0 {
            return Err("invalid quantity".into());
        }
        let rounded = asset.round_qty(order.quantity);
        if rounded <= 0.0 || (rounded - order.quantity).abs() > asset.lot_size * 1e-6 {
            return Err("quantity not a lot multiple or below min_qty".into());
        }
        if asset.venue != order.venue {
            return Err("venue does not match asset".into());
        }
        match (order.order_type, order.limit_price) {
            (OrderType::Market, _) => {}
            (_, Some(l)) if valid_price(l) => {}
            _ => return Err("limit/IOC order needs a valid limit price".into()),
        }
        if let Some(l) = order.limit_price {
            if !valid_price(l) {
                return Err("invalid limit price".into());
            }
        }
        Ok(())
    }

    /// TEFAS: the NAV for an order is available on the first business day after its trading day.
    fn nav_available_at(&self, now: Timestamp) -> Timestamp {
        let session_start = self.calendar.next_open(Venue::Tefas, now);
        let cutoff = self
            .calendar
            .order_cutoff(Venue::Tefas, session_start)
            .unwrap_or(session_start);
        self.calendar.next_open(Venue::Tefas, cutoff)
    }
}

#[async_trait]
impl BrokerAdapter for PaperBroker {
    fn name(&self) -> &str {
        "paper"
    }

    fn venues(&self) -> Vec<Venue> {
        vec![
            Venue::Bist,
            Venue::Tefas,
            Venue::Crypto,
            Venue::GoldSpot,
            Venue::CmeGlobex,
            Venue::Fx,
            Venue::UsEquity,
        ]
    }

    fn is_live(&self) -> bool {
        false
    }

    async fn place(&self, order: &Order) -> anyhow::Result<BrokerAck> {
        let now = self.clock.now();
        let mut st = self.lock();
        st.place_attempts += 1;
        if st.fail_remaining > 0 {
            st.fail_remaining -= 1;
            anyhow::bail!("injected paper broker failure");
        }
        if let Some(existing) = st.orders.get(&order.client_order_id) {
            return Ok(existing.ack());
        }
        let broker_order_id = format!("PAPER-{:06}", st.next_seq);
        st.next_seq += 1;
        let mut po = PaperOrder {
            broker_order_id,
            request: order.clone(),
            status: OrderStatus::Submitted,
            fills: Vec::new(),
            reject_reason: None,
            nav_available_at: None,
            placed_at: now,
        };
        match self.validate(order) {
            Err(reason) => Self::finish(&mut po, OrderStatus::Rejected, Some(reason)),
            Ok(()) => {
                if order.venue == Venue::Tefas {
                    po.nav_available_at = Some(self.nav_available_at(now));
                }
                self.evaluate(&mut st, &mut po, now);
            }
        }
        let ack = po.ack();
        st.orders.insert(order.client_order_id.clone(), po);
        Ok(ack)
    }

    async fn cancel(&self, client_order_id: &str) -> anyhow::Result<()> {
        let mut st = self.lock();
        let po = st
            .orders
            .get_mut(client_order_id)
            .ok_or_else(|| anyhow::anyhow!("unknown order {client_order_id}"))?;
        if !po.status.is_terminal() {
            po.status = OrderStatus::Cancelled;
        }
        Ok(())
    }

    async fn poll_order(&self, client_order_id: &str) -> anyhow::Result<BrokerAck> {
        let now = self.clock.now();
        let mut st = self.lock();
        let mut po = st
            .orders
            .remove(client_order_id)
            .ok_or_else(|| anyhow::anyhow!("unknown order {client_order_id}"))?;
        self.evaluate(&mut st, &mut po, now);
        let ack = po.ack();
        st.orders.insert(client_order_id.to_string(), po);
        Ok(ack)
    }

    async fn positions(&self) -> anyhow::Result<Vec<BrokerPosition>> {
        Ok(self
            .lock()
            .positions
            .iter()
            .filter(|(_, q)| q.abs() > DUST)
            .map(|(s, q)| BrokerPosition {
                symbol: s.clone(),
                quantity: *q,
            })
            .collect())
    }

    async fn cash(&self) -> anyhow::Result<f64> {
        Ok(self.lock().cash)
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn serves_every_venue_an_asset_can_trade_on() {
        // A venue missing here makes the engine reject every order for it.
        for v in [
            Venue::Bist,
            Venue::Tefas,
            Venue::Crypto,
            Venue::GoldSpot,
            Venue::CmeGlobex,
            Venue::Fx,
            Venue::UsEquity,
        ] {
            let broker = setup(cfg()).broker;
            assert!(broker.venues().contains(&v), "{v:?}");
        }
    }

    use super::*;
    use crate::calendar::StandardCalendar;
    use crate::config::CalendarConfig;
    use at_core::testkit::{sample_market_data, sample_universe, t0, FixedCalendar};
    use at_core::{new_id, InMemoryMarketData, Quote, SimClock};

    struct Fx {
        broker: PaperBroker,
        md: Arc<InMemoryMarketData>,
        clock: Arc<SimClock>,
        cal: Arc<FixedCalendar>,
    }

    fn setup(cfg: PaperConfig) -> Fx {
        let md = Arc::new(sample_market_data(t0()));
        let clock = Arc::new(SimClock::new(t0()));
        let cal = Arc::new(FixedCalendar::all_open());
        let broker = PaperBroker::new(
            cfg,
            Arc::new(sample_universe()),
            md.clone(),
            cal.clone(),
            clock.clone(),
        );
        Fx {
            broker,
            md,
            clock,
            cal,
        }
    }

    fn cfg() -> PaperConfig {
        PaperConfig {
            fee_bps: BTreeMap::new(),
            default_fee_bps: 10.0,
            slippage_bps: 5.0,
            urgent_extra_slippage_bps: 10.0,
            ..Default::default()
        }
    }

    fn order(symbol: &str, side: Side, qty: f64, ty: OrderType, limit: Option<f64>) -> Order {
        let venue = sample_universe().get(symbol).unwrap().venue;
        Order {
            id: new_id(),
            intent_id: new_id(),
            client_order_id: format!("{}-0", new_id()),
            broker: "paper".into(),
            venue,
            symbol: symbol.into(),
            side,
            quantity: qty,
            order_type: ty,
            limit_price: limit,
            status: OrderStatus::New,
            filled_qty: 0.0,
            avg_fill_price: None,
            created_at: t0(),
            updated_at: t0(),
            reject_reason: None,
            parent_order_id: None,
        }
    }

    #[tokio::test]
    async fn market_buy_fill_price_slippage_fee_and_cash() {
        let f = setup(cfg());
        let ack = f
            .broker
            .place(&order("THYAO", Side::Buy, 100.0, OrderType::Market, None))
            .await
            .unwrap();
        assert_eq!(ack.status, OrderStatus::Filled);
        let fill = &ack.fills[0];
        assert!((fill.price - 300.0 * 1.0005).abs() < 1e-9);
        assert!((fill.fee - 100.0 * fill.price * 0.001).abs() < 1e-9);
        assert!((f.broker.cash_now() - (1_000_000.0 - 100.0 * fill.price - fill.fee)).abs() < 1e-6);
        assert_eq!(f.broker.position_qty("THYAO"), 100.0);
    }

    #[tokio::test]
    async fn uses_bid_ask_when_present_and_urgent_extra_slippage_for_ioc() {
        let f = setup(cfg());
        f.md.update_quote(Quote {
            symbol: "THYAO".into(),
            bid: Some(299.0),
            ask: Some(301.0),
            last: 300.0,
            at: t0(),
        });
        let buy = f
            .broker
            .place(&order(
                "THYAO",
                Side::Buy,
                10.0,
                OrderType::Ioc,
                Some(310.0),
            ))
            .await
            .unwrap();
        assert!((buy.fills[0].price - 301.0 * (1.0 + 15.0 / 1e4)).abs() < 1e-9);
        let sell = f
            .broker
            .place(&order("THYAO", Side::Sell, 10.0, OrderType::Market, None))
            .await
            .unwrap();
        assert!((sell.fills[0].price - 299.0 * (1.0 - 5.0 / 1e4)).abs() < 1e-9);
    }

    #[tokio::test]
    async fn half_spread_applied_when_quote_has_no_sides() {
        let f = setup(cfg());
        f.md.update_quote(Quote {
            symbol: "THYAO".into(),
            bid: None,
            ask: None,
            last: 300.0,
            at: t0(),
        });
        let ack = f
            .broker
            .place(&order("THYAO", Side::Buy, 1.0, OrderType::Market, None))
            .await
            .unwrap();
        assert!((ack.fills[0].price - 300.0 * (1.0 + 5.0 / 1e4) * (1.0 + 5.0 / 1e4)).abs() < 1e-9);
    }

    #[tokio::test]
    async fn ioc_outside_limit_is_cancelled_without_fill() {
        let f = setup(cfg());
        let ack = f
            .broker
            .place(&order(
                "THYAO",
                Side::Buy,
                10.0,
                OrderType::Ioc,
                Some(299.0),
            ))
            .await
            .unwrap();
        assert_eq!(ack.status, OrderStatus::Cancelled);
        assert!(ack.fills.is_empty());
        assert_eq!(f.broker.cash_now(), 1_000_000.0);
    }

    #[tokio::test]
    async fn limit_rests_then_fills_when_price_improves() {
        let f = setup(cfg());
        let o = order("THYAO", Side::Buy, 10.0, OrderType::Limit, Some(299.0));
        let ack = f.broker.place(&o).await.unwrap();
        assert_eq!(ack.status, OrderStatus::Submitted);
        f.md.set_price("THYAO", 295.0, t0());
        let ack = f.broker.poll_order(&o.client_order_id).await.unwrap();
        assert_eq!(ack.status, OrderStatus::Filled);
        assert!(ack.fills[0].price <= 299.0);
    }

    #[tokio::test]
    async fn delayed_venue_fills_only_on_a_price_newer_than_the_order() {
        let mut c = cfg();
        c.delayed_venues.insert(Venue::Bist);
        c.max_quote_age_secs_by_venue.insert(Venue::Bist, 1800);
        let f = setup(c);
        // The feed is 15 minutes behind: at 10:20 the latest price is from 10:05.
        f.clock.set(t0() + Duration::minutes(20));
        f.md.set_price("THYAO", 300.0, t0() + Duration::minutes(5));
        let o = order("THYAO", Side::Buy, 10.0, OrderType::Market, None);
        let ack = f.broker.place(&o).await.unwrap();
        assert_eq!(
            ack.status,
            OrderStatus::Submitted,
            "a market order waits instead of using the old price"
        );
        // A price from 10:19 (still before the order) is not enough.
        f.md.set_price("THYAO", 301.0, t0() + Duration::minutes(19));
        f.clock.set(t0() + Duration::minutes(34));
        let ack = f.broker.poll_order(&o.client_order_id).await.unwrap();
        assert_eq!(ack.status, OrderStatus::Submitted);
        // The first price from after the order (10:21, seen at 10:36) fills it.
        f.md.set_price("THYAO", 310.0, t0() + Duration::minutes(21));
        f.clock.set(t0() + Duration::minutes(36));
        let ack = f.broker.poll_order(&o.client_order_id).await.unwrap();
        assert_eq!(ack.status, OrderStatus::Filled);
        assert!(ack.fills[0].price > 309.0, "{}", ack.fills[0].price);
    }

    #[tokio::test]
    async fn delayed_venue_rejects_a_price_from_after_the_close() {
        use chrono::{TimeZone, Utc};
        let mut c = cfg();
        c.delayed_venues.insert(Venue::Bist);
        // Wednesday 17:59 Istanbul (14:59 UTC): BIST is open when the order is placed...
        let placed = Utc.with_ymd_and_hms(2026, 3, 11, 14, 59, 0).unwrap();
        let md = Arc::new(sample_market_data(placed));
        let clock = Arc::new(SimClock::new(placed));
        let broker = PaperBroker::new(
            c,
            Arc::new(sample_universe()),
            md.clone(),
            Arc::new(StandardCalendar::new(CalendarConfig::default()).unwrap()),
            clock.clone(),
        );
        md.set_price("THYAO", 300.0, placed - Duration::minutes(15));
        let o = order("THYAO", Side::Buy, 10.0, OrderType::Market, None);
        assert_eq!(
            broker.place(&o).await.unwrap().status,
            OrderStatus::Submitted
        );
        // ...but the first delayed price newer than the order is from 18:01, after the close.
        md.set_price("THYAO", 305.0, placed + Duration::minutes(2));
        clock.set(placed + Duration::minutes(17));
        let ack = broker.poll_order(&o.client_order_id).await.unwrap();
        assert_eq!(ack.status, OrderStatus::Rejected);
        assert_eq!(ack.reject_reason.as_deref(), Some("venue closed"));
    }

    #[tokio::test]
    async fn idempotent_on_client_order_id() {
        let f = setup(cfg());
        let o = order("THYAO", Side::Buy, 10.0, OrderType::Market, None);
        let a = f.broker.place(&o).await.unwrap();
        let b = f.broker.place(&o).await.unwrap();
        assert_eq!(a, b);
        assert_eq!(f.broker.position_qty("THYAO"), 10.0);
        assert_eq!(f.broker.place_attempts(), 2);
    }

    #[tokio::test]
    async fn rejections() {
        let f = setup(cfg());
        let b = &f.broker;
        let r = |o: Order| async move { b.place(&o).await.unwrap() };
        let sell = r(order("THYAO", Side::Sell, 10.0, OrderType::Market, None)).await;
        assert_eq!(sell.status, OrderStatus::Rejected);
        assert_eq!(sell.reject_reason.as_deref(), Some("insufficient position"));
        let big = r(order("THYAO", Side::Buy, 1e9, OrderType::Market, None)).await;
        assert_eq!(big.reject_reason.as_deref(), Some("insufficient cash"));
        let ok = r(order("THYAO", Side::Buy, 10.0, OrderType::Market, None)).await;
        assert_eq!(ok.status, OrderStatus::Filled);
        let mut bad = order("THYAO", Side::Buy, 10.5, OrderType::Market, None);
        assert_eq!(r(bad.clone()).await.status, OrderStatus::Rejected);
        bad.quantity = f64::NAN;
        assert_eq!(r(bad.clone()).await.status, OrderStatus::Rejected);
        let no_limit = order("THYAO", Side::Buy, 1.0, OrderType::Ioc, None);
        assert_eq!(r(no_limit).await.status, OrderStatus::Rejected);
        let mut sym = order("THYAO", Side::Buy, 1.0, OrderType::Market, None);
        sym.symbol = "NOPE".into();
        assert_eq!(r(sym).await.status, OrderStatus::Rejected);
    }

    #[tokio::test]
    async fn invalid_or_missing_quotes_reject_market_orders() {
        let f = setup(cfg());
        for px in [f64::NAN, 0.0, -1.0, f64::INFINITY] {
            f.md.update_quote(Quote {
                symbol: "THYAO".into(),
                bid: None,
                ask: None,
                last: px,
                at: t0(),
            });
            let ack = f
                .broker
                .place(&order("THYAO", Side::Buy, 1.0, OrderType::Market, None))
                .await
                .unwrap();
            assert_eq!(ack.status, OrderStatus::Rejected, "price {px}");
            assert!(ack.fills.is_empty());
        }
        let empty = Arc::new(InMemoryMarketData::new());
        let b = PaperBroker::new(
            cfg(),
            Arc::new(sample_universe()),
            empty,
            f.cal.clone(),
            f.clock.clone(),
        );
        let ack = b
            .place(&order("THYAO", Side::Buy, 1.0, OrderType::Market, None))
            .await
            .unwrap();
        assert_eq!(ack.reject_reason.as_deref(), Some("no quote"));
    }

    #[tokio::test]
    async fn stale_quote_and_closed_venue_reject_market_orders() {
        let f = setup(cfg());
        f.clock.advance(Duration::seconds(901));
        let ack = f
            .broker
            .place(&order("THYAO", Side::Buy, 1.0, OrderType::Market, None))
            .await
            .unwrap();
        assert_eq!(ack.reject_reason.as_deref(), Some("stale quote"));
        f.clock.set(t0());
        f.cal.set_closed(Venue::Bist, true);
        let ack = f
            .broker
            .place(&order("THYAO", Side::Buy, 1.0, OrderType::Market, None))
            .await
            .unwrap();
        assert_eq!(ack.reject_reason.as_deref(), Some("venue closed"));
    }

    #[tokio::test]
    async fn fx_conversion_for_usd_assets() {
        let f = setup(cfg());
        let ack = f
            .broker
            .place(&order("US100", Side::Buy, 1.0, OrderType::Market, None))
            .await
            .unwrap();
        let px = ack.fills[0].price;
        assert!((px - 21_000.0 * 1.0005).abs() < 1e-6);
        let expected = px * 43.0;
        assert!((f.broker.cash_now() - (1_000_000.0 - expected - expected * 0.001)).abs() < 1e-3);
    }

    #[tokio::test]
    async fn failure_injection_then_success() {
        let f = setup(cfg());
        f.broker.fail_next(2);
        let o = order("THYAO", Side::Buy, 1.0, OrderType::Market, None);
        assert!(f.broker.place(&o).await.is_err());
        assert!(f.broker.place(&o).await.is_err());
        assert_eq!(
            f.broker.place(&o).await.unwrap().status,
            OrderStatus::Filled
        );
        assert_eq!(f.broker.position_qty("THYAO"), 1.0);
    }

    #[tokio::test]
    async fn cancel_resting_limit_and_unknown_order() {
        let f = setup(cfg());
        let o = order("THYAO", Side::Buy, 1.0, OrderType::Limit, Some(100.0));
        f.broker.place(&o).await.unwrap();
        f.broker.cancel(&o.client_order_id).await.unwrap();
        assert_eq!(
            f.broker
                .poll_order(&o.client_order_id)
                .await
                .unwrap()
                .status,
            OrderStatus::Cancelled
        );
        assert!(f.broker.cancel("nope").await.is_err());
        assert!(f.broker.poll_order("nope").await.is_err());
    }

    #[tokio::test]
    async fn tefas_fills_next_business_day_at_that_days_quote() {
        let md = Arc::new(sample_market_data(t0()));
        let clock = Arc::new(SimClock::new(t0())); // Wed 12:00 Istanbul, before cut-off
        let cal = Arc::new(StandardCalendar::new(CalendarConfig::default()).unwrap());
        let b = PaperBroker::new(
            cfg(),
            Arc::new(sample_universe()),
            md.clone(),
            cal,
            clock.clone(),
        );
        let o = order("FUND_MM", Side::Buy, 1000.0, OrderType::Market, None);
        let ack = b.place(&o).await.unwrap();
        assert_eq!(ack.status, OrderStatus::Submitted);
        // Same day after cut-off and the next morning before open: still pending.
        clock.set(t0() + Duration::hours(3));
        assert_eq!(
            b.poll_order(&o.client_order_id).await.unwrap().status,
            OrderStatus::Submitted
        );
        // Thursday 09:00 Istanbul = 06:00 UTC: NAV available; fills at that day's quote, no slippage/spread.
        let thu = t0() - Duration::hours(3) + Duration::days(1) + Duration::hours(0);
        clock.set(thu);
        md.set_price("FUND_MM", 2.6, thu);
        let ack = b.poll_order(&o.client_order_id).await.unwrap();
        assert_eq!(ack.status, OrderStatus::Filled);
        assert_eq!(ack.fills[0].price, 2.6);
        assert!((ack.fills[0].fee - 1000.0 * 2.6 * 0.001).abs() < 1e-9);
        assert_eq!(b.position_qty("FUND_MM"), 1000.0);
    }

    #[tokio::test]
    async fn tefas_order_after_cutoff_waits_one_more_day() {
        let md = Arc::new(sample_market_data(t0()));
        let clock = Arc::new(SimClock::new(t0() + Duration::hours(3))); // 15:00 Istanbul Wed
        let cal = Arc::new(StandardCalendar::new(CalendarConfig::default()).unwrap());
        let b = PaperBroker::new(
            cfg(),
            Arc::new(sample_universe()),
            md.clone(),
            cal,
            clock.clone(),
        );
        let o = order("FUND_MM", Side::Buy, 1000.0, OrderType::Market, None);
        b.place(&o).await.unwrap();
        // Thursday 09:00 is the trading day; its NAV is available Friday 09:00.
        clock.set(t0() - Duration::hours(3) + Duration::days(1));
        assert_eq!(
            b.poll_order(&o.client_order_id).await.unwrap().status,
            OrderStatus::Submitted
        );
        clock.set(t0() - Duration::hours(3) + Duration::days(2));
        md.set_price("FUND_MM", 2.55, clock.now());
        assert_eq!(
            b.poll_order(&o.client_order_id).await.unwrap().status,
            OrderStatus::Filled
        );
    }

    #[tokio::test]
    async fn tefas_limit_violated_at_nav_cancels() {
        let md = Arc::new(sample_market_data(t0()));
        let clock = Arc::new(SimClock::new(t0()));
        let cal = Arc::new(StandardCalendar::new(CalendarConfig::default()).unwrap());
        let b = PaperBroker::new(
            cfg(),
            Arc::new(sample_universe()),
            md.clone(),
            cal,
            clock.clone(),
        );
        let o = order("FUND_MM", Side::Buy, 1000.0, OrderType::Limit, Some(2.51));
        b.place(&o).await.unwrap();
        let thu = t0() - Duration::hours(3) + Duration::days(1);
        clock.set(thu);
        md.set_price("FUND_MM", 2.7, thu);
        let ack = b.poll_order(&o.client_order_id).await.unwrap();
        assert_eq!(ack.status, OrderStatus::Cancelled);
        assert!(ack.fills.is_empty());
    }

    #[tokio::test]
    async fn positions_report_sorted_nonzero() {
        let f = setup(cfg());
        f.broker
            .place(&order("THYAO", Side::Buy, 10.0, OrderType::Market, None))
            .await
            .unwrap();
        f.broker
            .place(&order("ASELS", Side::Buy, 5.0, OrderType::Market, None))
            .await
            .unwrap();
        f.broker
            .place(&order("THYAO", Side::Sell, 10.0, OrderType::Market, None))
            .await
            .unwrap();
        let p = f.broker.positions().await.unwrap();
        assert_eq!(
            p,
            vec![BrokerPosition {
                symbol: "ASELS".into(),
                quantity: 5.0
            }]
        );
        assert!(!f.broker.is_live());
    }
}
