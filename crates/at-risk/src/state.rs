//! Mutable counters behind the engine's mutex: mode, idempotency keys, cooldowns, order rate,
//! turnover. Nothing here does I/O or reads a clock; callers pass `now`.

use std::collections::{BTreeMap, VecDeque};

use at_core::{Direction, EventState, Id, Side, Timestamp, TradingMode};
use chrono::{Duration, NaiveDate};

use crate::breaker::{istanbul_day, BreakerState};

/// Idempotency key of a signal: `(event_id, symbol, event_state, direction)`.
pub type SeenKey = (Id, String, EventState, Direction);

/// How long idempotency keys are remembered. Far longer than any signal's maximum age.
const SEEN_RETENTION: Duration = Duration::days(7);

/// Notional traded on one Istanbul day.
#[derive(Debug, Default, Clone, Copy)]
struct Turnover {
    day: Option<NaiveDate>,
    notional: f64,
}

/// All mutable engine state.
#[derive(Debug)]
pub struct EngineState {
    pub mode: TradingMode,
    pub mode_reason: String,
    pub breaker: BreakerState,
    seen: BTreeMap<SeenKey, Timestamp>,
    last_trade: BTreeMap<String, (Side, Timestamp)>,
    orders: VecDeque<Timestamp>,
    turnover: Turnover,
    /// `(event, symbol)` -> expiry of the unwind intent already emitted for it.
    unwinds: BTreeMap<(Id, String), Timestamp>,
}

impl EngineState {
    pub fn new() -> Self {
        EngineState {
            mode: TradingMode::Normal,
            mode_reason: "initial".into(),
            breaker: BreakerState::default(),
            seen: BTreeMap::new(),
            last_trade: BTreeMap::new(),
            orders: VecDeque::new(),
            turnover: Turnover::default(),
            unwinds: BTreeMap::new(),
        }
    }

    /// Drop everything that has aged out. Call at the start of every evaluation.
    pub fn prune(&mut self, now: Timestamp) {
        self.seen.retain(|_, t| now - *t < SEEN_RETENTION);
        while self
            .orders
            .front()
            .is_some_and(|t| now - *t >= Duration::hours(1))
        {
            self.orders.pop_front();
        }
        self.unwinds.retain(|_, exp| *exp > now);
        // Cooldown entries are tiny and bounded by the universe size; keep them.
    }

    pub fn has_seen(&self, key: &SeenKey) -> bool {
        self.seen.contains_key(key)
    }

    pub fn mark_seen(&mut self, key: SeenKey, now: Timestamp) {
        self.seen.insert(key, now);
    }

    pub fn orders_last_hour(&self) -> u32 {
        u32::try_from(self.orders.len()).unwrap_or(u32::MAX)
    }

    /// Traded notional (base currency) on the Istanbul day containing `now`.
    pub fn turnover_today(&self, now: Timestamp) -> f64 {
        if self.turnover.day == Some(istanbul_day(now)) {
            self.turnover.notional
        } else {
            0.0
        }
    }

    /// Record an emitted order: rate counter, turnover and, when `cooldown` is set, the cooldown clock.
    pub fn record_order(
        &mut self,
        symbol: &str,
        side: Side,
        notional_base: f64,
        now: Timestamp,
        cooldown: bool,
    ) {
        self.orders.push_back(now);
        let day = istanbul_day(now);
        if self.turnover.day != Some(day) {
            self.turnover = Turnover {
                day: Some(day),
                notional: 0.0,
            };
        }
        if notional_base.is_finite() && notional_base > 0.0 {
            self.turnover.notional += notional_base;
        }
        if cooldown {
            self.last_trade.insert(symbol.to_string(), (side, now));
        }
    }

    pub fn last_trade(&self, symbol: &str) -> Option<(Side, Timestamp)> {
        self.last_trade.get(symbol).copied()
    }

    /// True while an unwind already emitted for `(event, symbol)` has not expired.
    pub fn unwind_pending(&self, event: Id, symbol: &str, now: Timestamp) -> bool {
        self.unwinds
            .get(&(event, symbol.to_string()))
            .is_some_and(|exp| *exp > now)
    }

    pub fn mark_unwind(&mut self, event: Id, symbol: &str, expires_at: Timestamp) {
        self.unwinds.insert((event, symbol.to_string()), expires_at);
    }
}

impl Default for EngineState {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use at_core::new_id;
    use at_core::testkit::t0;

    #[test]
    fn order_window_rolls() {
        let mut s = EngineState::new();
        s.record_order("A", Side::Buy, 10.0, t0(), true);
        s.record_order("B", Side::Buy, 10.0, t0() + Duration::minutes(30), true);
        s.prune(t0() + Duration::minutes(59));
        assert_eq!(s.orders_last_hour(), 2);
        s.prune(t0() + Duration::minutes(61));
        assert_eq!(s.orders_last_hour(), 1);
        s.prune(t0() + Duration::minutes(91));
        assert_eq!(s.orders_last_hour(), 0);
    }

    #[test]
    fn turnover_resets_on_new_istanbul_day() {
        let mut s = EngineState::new();
        s.record_order("A", Side::Sell, 100.0, t0(), true);
        s.record_order("A", Side::Sell, f64::NAN, t0(), true);
        assert_eq!(s.turnover_today(t0()), 100.0);
        assert_eq!(s.turnover_today(t0() + Duration::days(1)), 0.0);
        s.record_order("A", Side::Sell, 50.0, t0() + Duration::days(1), true);
        assert_eq!(s.turnover_today(t0() + Duration::days(1)), 50.0);
    }

    #[test]
    fn seen_keys_expire() {
        let mut s = EngineState::new();
        let k = (
            new_id(),
            "A".to_string(),
            EventState::Rumor,
            Direction::Bullish,
        );
        s.mark_seen(k.clone(), t0());
        assert!(s.has_seen(&k));
        s.prune(t0() + Duration::days(8));
        assert!(!s.has_seen(&k));
    }

    #[test]
    fn unwind_marker_expires() {
        let mut s = EngineState::new();
        let e = new_id();
        s.mark_unwind(e, "A", t0() + Duration::hours(1));
        assert!(s.unwind_pending(e, "A", t0()));
        assert!(!s.unwind_pending(e, "A", t0() + Duration::hours(2)));
    }

    #[test]
    fn last_trade_recorded() {
        let mut s = EngineState::new();
        s.record_order("A", Side::Buy, 1.0, t0(), true);
        s.record_order("H", Side::Sell, 1.0, t0(), false);
        assert_eq!(s.last_trade("H"), None);
        assert_eq!(s.last_trade("A"), Some((Side::Buy, t0())));
        assert_eq!(s.last_trade("B"), None);
    }
}
