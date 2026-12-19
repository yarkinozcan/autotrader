//! The risk engine: wiring, mode handling, snapshot breakers, debunk unwinds, and the final
//! conversion of planned legs into protected order intents.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard};

use at_core::Venue;
use at_core::{
    new_id, Alert, AssetUniverse, Clock, EventState, EventUpdate, Id, IntentKind, MarketCalendar,
    MarketData, OrderIntent, PortfolioSnapshot, RiskDecision, RiskGate, Severity, Side, Signal,
    Timestamp, TradingMode, Urgency, Verdict,
};
use chrono::Duration;

use crate::breaker::{BreakerEvent, TripKind};
use crate::config::RiskConfig;
use crate::plan::{Leg, Planner};
use crate::pricing::PriceSource;
use crate::sizing::{protection_price, round_within};
use crate::state::EngineState;
use crate::trace::Trace;

/// `t + secs`, saturating instead of panicking on absurd inputs.
pub(crate) fn add_secs(t: Timestamp, secs: u64) -> Timestamp {
    let secs = i64::try_from(secs.min(3650 * 86_400)).unwrap_or(i64::MAX);
    t.checked_add_signed(Duration::seconds(secs)).unwrap_or(t)
}

/// Deterministic risk engine and hard gatekeeper. See the crate README for the rule list.
pub struct RiskEngine {
    pub(crate) cfg: RiskConfig,
    pub(crate) universe: Arc<AssetUniverse>,
    pub(crate) md: Arc<dyn MarketData>,
    pub(crate) calendar: Arc<dyn MarketCalendar>,
    clock: Arc<dyn Clock>,
    state: Mutex<EngineState>,
}

impl std::fmt::Debug for RiskEngine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RiskEngine")
            .field("cfg", &self.cfg)
            .finish_non_exhaustive()
    }
}

impl RiskEngine {
    /// Validate `cfg` against the universe and build the engine in `Normal` mode.
    ///
    /// Fails on an invalid config, or when a rotation target is missing from the universe or
    /// not tradeable. Unknown group names in `max_group_weight` only produce a warning.
    pub fn new(
        cfg: RiskConfig,
        universe: Arc<AssetUniverse>,
        md: Arc<dyn MarketData>,
        calendar: Arc<dyn MarketCalendar>,
        clock: Arc<dyn Clock>,
    ) -> anyhow::Result<Self> {
        cfg.validate()?;
        for (catalyst, targets) in &cfg.rotation {
            for t in targets {
                match universe.get(&t.symbol) {
                    None => anyhow::bail!(
                        "risk.rotation.{catalyst}: symbol {} is not in the universe",
                        t.symbol
                    ),
                    Some(a) if !a.tradeable => {
                        anyhow::bail!(
                            "risk.rotation.{catalyst}: symbol {} is not tradeable",
                            t.symbol
                        )
                    }
                    Some(_) => {}
                }
            }
        }
        for g in cfg.max_group_weight.keys() {
            if universe.in_group(g).next().is_none() {
                tracing::warn!(group = %g, "risk.max_group_weight names a group no asset belongs to");
            }
        }
        Ok(RiskEngine {
            cfg,
            universe,
            md,
            calendar,
            clock,
            state: Mutex::new(EngineState::new()),
        })
    }

    /// The validated configuration in force.
    pub fn config(&self) -> &RiskConfig {
        &self.cfg
    }

    pub(crate) fn price_source(&self, now: Timestamp) -> PriceSource<'_> {
        PriceSource {
            md: self.md.as_ref(),
            calendar: self.calendar.as_ref(),
            universe: &self.universe,
            cfg: &self.cfg,
            now,
        }
    }

    fn lock(&self) -> Result<MutexGuard<'_, EngineState>, ()> {
        self.state.lock().map_err(|_| ())
    }

    /// Lock that never fails: used by mode control, which must work even after a panic elsewhere.
    fn lock_always(&self) -> MutexGuard<'_, EngineState> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn band(&self, u: Urgency) -> f64 {
        match u {
            Urgency::Urgent => self.cfg.band_urgent,
            Urgency::Normal => self.cfg.band_normal,
        }
    }

    /// Expiry: `not_before + ttl_scheduled` for scheduled intents, `now + ttl` otherwise.
    fn expiry(&self, now: Timestamp, urgency: Urgency, not_before: Option<Timestamp>) -> Timestamp {
        match (not_before, urgency) {
            (Some(nb), _) => add_secs(nb, self.cfg.ttl_scheduled_secs),
            (None, Urgency::Urgent) => add_secs(now, self.cfg.ttl_urgent_secs),
            (None, Urgency::Normal) => add_secs(now, self.cfg.ttl_normal_secs),
        }
    }

    /// Rule 11: attach the price-protection band and expiry.
    fn make_intent(
        &self,
        leg: &Leg,
        decision_id: Id,
        signal: Option<&Signal>,
        event_id: Option<Id>,
        now: Timestamp,
    ) -> OrderIntent {
        let nb = leg.not_before.map(|t| t.max(now));
        // TEFAS fills at the next NAV, unknown when the order is placed: no band can be honoured.
        let tefas = self
            .universe
            .get(&leg.symbol)
            .is_some_and(|a| a.venue == Venue::Tefas);
        // Scheduled reductions must survive an opening gap; risk-adding legs keep the tight bands.
        let scheduled_reduce = leg.is_risk_reducing() && nb.is_some_and(|t| t > now);
        let band = if scheduled_reduce {
            self.cfg.band_scheduled_reduce
        } else {
            self.band(leg.urgency)
        };
        let limit = (!tefas).then(|| protection_price(leg.priced.reference, leg.side, band));
        OrderIntent {
            id: new_id(),
            decision_id,
            signal_id: signal.map(|s| s.id),
            event_id,
            created_at: now,
            symbol: leg.symbol.clone(),
            side: leg.side,
            quantity: leg.qty,
            kind: leg.kind,
            urgency: leg.urgency,
            reference_price: leg.priced.reference,
            limit_price: limit,
            not_before: nb,
            expires_at: self.expiry(now, leg.urgency, nb),
        }
    }

    fn rejected(
        &self,
        now: Timestamp,
        signal: Option<&Signal>,
        event_id: Option<Id>,
        tr: Trace,
    ) -> RiskDecision {
        RiskDecision {
            id: new_id(),
            signal_id: signal.map(|s| s.id),
            event_id,
            at: now,
            verdict: Verdict::Rejected,
            reasons: tr.reasons,
            checks: tr.checks,
            intents: vec![],
        }
    }

    fn intent_summary(i: &OrderIntent) -> String {
        format!(
            "{:?} {:?} {} {} ref {:.6} limit {} not_before {:?} expires {}",
            i.kind,
            i.side,
            i.quantity,
            i.symbol,
            i.reference_price,
            i.limit_price.map_or_else(
                || "none (TEFAS executes at next NAV)".to_string(),
                |l| format!("{l:.6}")
            ),
            i.not_before,
            i.expires_at
        )
    }
}

impl RiskGate for RiskEngine {
    fn evaluate(&self, signal: &Signal, portfolio: &PortfolioSnapshot) -> RiskDecision {
        let now = self.clock.now();
        let mut tr = Trace::default();
        let Ok(mut st) = self.lock() else {
            tracing::error!("risk state mutex poisoned: failing closed");
            tr.fail("internal", "risk state is poisoned; refusing to trade");
            return self.rejected(now, Some(signal), Some(signal.event_id), tr);
        };
        st.prune(now);
        let planned = Planner {
            eng: self,
            st: &mut st,
            tr: &mut tr,
            now,
            signal,
            pf: portfolio,
        }
        .run();
        let mut plan = match planned {
            Ok(p) => p,
            Err(_) => {
                let d = self.rejected(now, Some(signal), Some(signal.event_id), tr);
                tracing::info!(signal = %signal.id, symbol = %signal.symbol, reasons = ?d.reasons, "risk rejected signal");
                return d;
            }
        };

        // Defence in depth: the planner already honours the mode, this guarantees it.
        let mode = st.mode;
        let before = plan.legs.len();
        plan.legs.retain(|l| match mode {
            TradingMode::Normal => true,
            TradingMode::ReduceOnly => l.is_risk_reducing(),
            TradingMode::Halted => false,
        });
        if plan.legs.len() != before {
            tracing::error!(
                dropped = before - plan.legs.len(),
                "mode filter removed legs the planner should not have produced"
            );
            plan.modified = true;
        }
        if plan.legs.is_empty() {
            tr.fail("mode", format!("no leg survives mode {mode:?}"));
            return self.rejected(now, Some(signal), Some(signal.event_id), tr);
        }

        let decision_id = new_id();
        let intents: Vec<OrderIntent> = plan
            .legs
            .iter()
            .map(|l| self.make_intent(l, decision_id, Some(signal), Some(signal.event_id), now))
            .collect();
        tr.pass(
            "price_protection",
            format!(
                "bands urgent {:.1}% / normal {:.1}% / scheduled reduce {:.1}% (TEFAS: no limit, fills at next NAV); {}",
                self.cfg.band_urgent * 100.0,
                self.cfg.band_normal * 100.0,
                self.cfg.band_scheduled_reduce * 100.0,
                intents
                    .iter()
                    .map(Self::intent_summary)
                    .collect::<Vec<_>>()
                    .join(" | ")
            ),
        );

        // Commit counters only once the decision is final.
        st.mark_seen(
            (
                signal.event_id,
                signal.symbol.clone(),
                signal.event_state,
                signal.direction,
            ),
            now,
        );
        for (leg, intent) in plan.legs.iter().zip(&intents) {
            let cooldown = matches!(
                leg.kind,
                IntentKind::Reduce | IntentKind::Increase | IntentKind::Rotate
            );
            st.record_order(&intent.symbol, intent.side, leg.notional(), now, cooldown);
        }

        let verdict = if plan.modified {
            Verdict::Modified
        } else {
            Verdict::Approved
        };
        let mut reasons = tr.reasons;
        reasons.push(format!("{} intent(s) emitted", intents.len()));
        tracing::info!(signal = %signal.id, symbol = %signal.symbol, ?verdict, intents = intents.len(), "risk decision");
        RiskDecision {
            id: decision_id,
            signal_id: Some(signal.id),
            event_id: Some(signal.event_id),
            at: now,
            verdict,
            reasons,
            checks: tr.checks,
            intents,
        }
    }

    fn on_event_update(
        &self,
        update: &EventUpdate,
        portfolio: &PortfolioSnapshot,
    ) -> Option<RiskDecision> {
        if update.event.state != EventState::Debunked {
            return None;
        }
        let event_id = update.event.id;
        // Net attributed quantity per symbol, sorted for determinism.
        let mut exposure: BTreeMap<&str, f64> = BTreeMap::new();
        for e in portfolio.exposure_for_event(event_id) {
            if e.quantity.is_finite() && e.quantity != 0.0 {
                *exposure.entry(e.symbol.as_str()).or_insert(0.0) += e.quantity;
            }
        }
        if exposure.is_empty() {
            return None;
        }
        let now = self.clock.now();
        let mut tr = Trace::default();
        let Ok(mut st) = self.lock() else {
            tr.fail("internal", "risk state is poisoned; refusing to trade");
            return Some(self.rejected(now, None, Some(event_id), tr));
        };
        st.prune(now);
        if st.mode == TradingMode::Halted {
            tr.fail(
                "mode",
                format!(
                    "halted ({}): unwind postponed to the operator",
                    st.mode_reason
                ),
            );
            return Some(self.rejected(now, None, Some(event_id), tr));
        }
        tr.pass("mode", format!("{:?}: Unwind intents are allowed", st.mode));

        let decision_id = new_id();
        let mut intents: Vec<OrderIntent> = Vec::new();
        let mut skipped = false;
        for (symbol, e) in exposure {
            let name = format!("unwind.{symbol}");
            let held = portfolio.quantity(symbol);
            let (side, cap) = if e > 0.0 && held > 0.0 {
                (Side::Sell, e.min(held))
            } else if e < 0.0 && held < 0.0 {
                (Side::Buy, e.abs().min(held.abs()))
            } else {
                tr.pass(
                    name,
                    format!("nothing to unwind: attributed {e} vs held {held}"),
                );
                continue;
            };
            let Some(asset) = self.universe.get(symbol) else {
                tr.check(name, false, "symbol not in the universe");
                tr.note(format!("unwind of {symbol} skipped: not in the universe"));
                skipped = true;
                continue;
            };
            if st.unwind_pending(event_id, symbol, now) {
                tr.pass(
                    name,
                    "an unwind for this event and symbol is already pending",
                );
                continue;
            }
            let qty = round_within(asset, cap, cap);
            if qty <= 0.0 {
                tr.check(name, false, format!("quantity {cap} rounds to zero lots"));
                tr.note(format!(
                    "unwind of {symbol} skipped: {cap} is below one lot"
                ));
                skipped = true;
                continue;
            }
            let priced = match self.price_source(now).price(asset) {
                Ok(p) => p,
                Err(err) => {
                    tr.check(name, false, format!("no usable price: {err}"));
                    tr.note(format!("unwind of {symbol} skipped: {err}"));
                    skipped = true;
                    continue;
                }
            };
            let not_before = if priced.status.open {
                None
            } else if priced.status.ready_at - now
                > Duration::days(i64::from(self.cfg.max_schedule_days))
            {
                tr.check(name, false, "next open is beyond max_schedule_days");
                tr.note(format!(
                    "unwind of {symbol} skipped: next open too far away"
                ));
                skipped = true;
                continue;
            } else {
                Some(priced.status.ready_at)
            };
            let leg = Leg {
                symbol: symbol.to_string(),
                side,
                qty,
                kind: IntentKind::Unwind,
                urgency: Urgency::Normal,
                priced,
                not_before,
            };
            let intent = self.make_intent(&leg, decision_id, None, Some(event_id), now);
            tr.pass(
                name,
                format!(
                    "{} (attributed {e}, held {held})",
                    Self::intent_summary(&intent)
                ),
            );
            st.mark_unwind(event_id, symbol, intent.expires_at);
            st.record_order(symbol, side, leg.notional(), now, true);
            intents.push(intent);
        }
        let verdict = match (intents.is_empty(), skipped) {
            (true, _) => Verdict::Rejected,
            (false, true) => Verdict::Modified,
            (false, false) => Verdict::Approved,
        };
        let mut reasons = tr.reasons;
        if intents.is_empty() && reasons.is_empty() {
            reasons.push("debunk: nothing left to unwind".to_string());
        }
        tracing::info!(event = %event_id, ?verdict, intents = intents.len(), "risk debunk unwind");
        Some(RiskDecision {
            id: decision_id,
            signal_id: None,
            event_id: Some(event_id),
            at: now,
            verdict,
            reasons,
            checks: tr.checks,
            intents,
        })
    }

    fn on_snapshot(&self, portfolio: &PortfolioSnapshot) -> Vec<Alert> {
        let now = self.clock.now();
        let mut st = self.lock_always();
        let mut alerts = Vec::new();
        if !(portfolio.equity.is_finite() && portfolio.equity > 0.0) {
            // Fail closed: an unusable equity figure means we cannot size or monitor anything.
            if crate::breaker::mode_rank(st.mode) < crate::breaker::mode_rank(self.cfg.breaker_mode)
            {
                st.mode = self.cfg.breaker_mode;
                st.mode_reason = "invalid portfolio equity".into();
                alerts.push(Alert::new(
                    now,
                    Severity::Critical,
                    "risk.circuit_breaker",
                    format!(
                        "snapshot equity {} is not finite and positive; mode set to {:?}",
                        portfolio.equity, st.mode
                    ),
                ));
            }
            tracing::error!(equity = portfolio.equity, "invalid snapshot equity");
            return alerts;
        }
        let current = st.mode;
        let outcome = st
            .breaker
            .observe(&self.cfg, portfolio.at, portfolio.equity, current);
        if let Some(m) = outcome.new_mode {
            st.mode = m;
        }
        for ev in outcome.events {
            match ev {
                BreakerEvent::Tripped {
                    kind,
                    drawdown,
                    limit,
                    hwm,
                    equity,
                } => {
                    let label = match kind {
                        TripKind::Daily => "daily",
                        TripKind::Weekly => "weekly",
                    };
                    let reason = format!("{label} drawdown {:.2}% > {:.2}% (high-water {hwm:.2}, equity {equity:.2})", drawdown * 100.0, limit * 100.0);
                    if outcome.new_mode.is_some() {
                        st.mode_reason = reason.clone();
                    }
                    tracing::error!(%reason, mode = ?st.mode, "circuit breaker tripped");
                    alerts.push(Alert::new(
                        now,
                        Severity::Critical,
                        "risk.circuit_breaker",
                        format!("{reason}; trading mode now {:?}", st.mode),
                    ));
                }
                BreakerEvent::Resumed { kind } => {
                    st.mode_reason = "auto_resume".into();
                    tracing::warn!(?kind, "circuit breaker auto-resumed");
                    alerts.push(Alert::new(
                        now,
                        Severity::Warning,
                        "risk.circuit_breaker",
                        format!("{kind:?} breaker period ended: auto-resumed to Normal"),
                    ));
                }
            }
        }
        alerts
    }

    fn mode(&self) -> TradingMode {
        self.lock_always().mode
    }

    fn set_mode(&self, mode: TradingMode, reason: &str) {
        let mut st = self.lock_always();
        tracing::warn!(from = ?st.mode, to = ?mode, reason, "risk mode changed manually");
        st.mode = mode;
        st.mode_reason = reason.to_string();
        st.breaker.manual_override(mode);
    }
}
