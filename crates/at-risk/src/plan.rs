//! Planning of one signal: rules 1-10 of the evaluation order. Produces [`Leg`]s; the engine
//! turns them into order intents (rule 11, price protection) and commits counters.

use at_core::{
    Asset, Direction, EventState, IntentKind, PortfolioSnapshot, Side, Signal, Timestamp,
    TradingMode, Urgency,
};
use chrono::Duration;

use crate::config::catalyst_key;
use crate::engine::RiskEngine;
use crate::limits::{event_room, group_rooms, position_room, turnover_room, Book, Room};
use crate::pricing::{finite_pos, PriceSource, Priced};
use crate::sizing::{increase_value, reduce_quantity, round_within};
use crate::state::EngineState;
use crate::trace::{Stop, Trace};

/// One planned order, before price protection and ids are attached.
#[derive(Debug, Clone)]
pub(crate) struct Leg {
    pub symbol: String,
    pub side: Side,
    pub qty: f64,
    pub kind: IntentKind,
    pub urgency: Urgency,
    pub priced: Priced,
    pub not_before: Option<Timestamp>,
}

impl Leg {
    /// Reference notional in base currency.
    pub fn notional(&self) -> f64 {
        self.qty * self.priced.unit_base()
    }

    /// Whether this leg can only lower risk (never adds exposure).
    pub fn is_risk_reducing(&self) -> bool {
        matches!(self.kind, IntentKind::Reduce | IntentKind::Unwind)
    }
}

pub(crate) struct Plan {
    pub legs: Vec<Leg>,
    /// Quantities were clipped or a secondary leg was dropped.
    pub modified: bool,
}

struct Req<'a> {
    asset: &'a Asset,
    priced: &'a Priced,
    side: Side,
    desired_qty: f64,
    band: f64,
    /// Extra value cap (cash for buys, proceeds for rotation).
    budget: Option<(&'static str, f64)>,
}

struct Fit {
    qty: f64,
    /// Sizing unit price (limit price for buys, reference for sells), base currency.
    unit: f64,
    clipped: bool,
}

pub(crate) struct Planner<'a> {
    pub eng: &'a RiskEngine,
    pub st: &'a mut EngineState,
    pub tr: &'a mut Trace,
    pub now: Timestamp,
    pub signal: &'a Signal,
    pub pf: &'a PortfolioSnapshot,
}

struct Run {
    book: Book,
    turnover_used: f64,
    orders_used: u32,
    legs: Vec<Leg>,
    modified: bool,
}

impl<'a> Planner<'a> {
    fn band(&self, u: Urgency) -> f64 {
        match u {
            Urgency::Urgent => self.eng.cfg.band_urgent,
            Urgency::Normal => self.eng.cfg.band_normal,
        }
    }

    fn prices(&self) -> PriceSource<'_> {
        self.eng.price_source(self.now)
    }

    /// Cooldown rule: an opposite trade within `cooldown_hours` blocks unless the event is Confirmed.
    fn cooldown_hit(&self, symbol: &str, side: Side) -> Option<String> {
        if self.signal.event_state == EventState::Confirmed {
            return None;
        }
        let (last_side, at) = self.st.last_trade(symbol)?;
        let window = Duration::hours(i64::from(self.eng.cfg.cooldown_hours));
        (last_side == side.opposite() && self.now - at < window).then(|| {
            format!(
                "last trade on {symbol} was {last_side:?} {}s ago (< {}h) and event is {:?}, not Confirmed",
                (self.now - at).num_seconds(),
                self.eng.cfg.cooldown_hours,
                self.signal.event_state
            )
        })
    }

    /// `Ok(None)` when executable now, `Ok(Some(t))` when it must wait until `t`.
    fn not_before(
        &self,
        status: crate::schedule::VenueStatus,
    ) -> Result<Option<Timestamp>, String> {
        if status.open {
            return Ok(None);
        }
        let days = i64::from(self.eng.cfg.max_schedule_days);
        if status.ready_at - self.now > Duration::days(days) {
            return Err(format!(
                "next open {} is more than {days} days away",
                status.ready_at
            ));
        }
        Ok(Some(status.ready_at))
    }

    /// Clip a risk-adding leg against cash/budget, position, group, event, turnover and order rate.
    /// Appends one check per limit. `Err` carries the reason when nothing fits.
    fn fit(&mut self, run: &Run, r: &Req<'_>, slots: u32) -> Result<Fit, String> {
        let eng: &'a RiskEngine = self.eng;
        let cfg = &eng.cfg;
        let unit = match r.side {
            Side::Buy => r.priced.unit_base() * (1.0 + r.band),
            Side::Sell => r.priced.unit_base(),
        };
        if !finite_pos(unit) {
            return Err(format!("{}: sizing price invalid", r.asset.symbol));
        }
        let desired_value = r.desired_qty * unit;
        let mut rooms: Vec<Room> = Vec::new();
        if let Some((name, v)) = r.budget {
            let room = v.max(0.0);
            rooms.push(Room {
                name: name.into(),
                room,
                detail: format!("budget {room:.2}"),
            });
        }
        rooms.push(position_room(&run.book, cfg, r.asset, r.side));
        rooms.extend(group_rooms(&run.book, cfg, &eng.universe, r.asset));
        rooms.push(event_room(&run.book, cfg));
        rooms.push(turnover_room(&run.book, cfg, run.turnover_used));

        let mut min_room = f64::INFINITY;
        let mut binding = String::new();
        let mut empty: Option<String> = None;
        for room in &rooms {
            let passed = room.room > 0.0;
            let clips = room.room < desired_value;
            self.tr.check(
                room.name.clone(),
                passed,
                format!(
                    "{} {}: desired {:.2}; {}",
                    r.asset.symbol,
                    if clips { "CLIPS" } else { "fits" },
                    desired_value,
                    room.detail
                ),
            );
            if !passed && empty.is_none() {
                empty = Some(format!("{}: no room ({})", room.name, room.detail));
            }
            if room.room < min_room {
                min_room = room.room;
                binding = room.name.clone();
            }
        }
        if let Some(e) = empty {
            return Err(e);
        }
        let max_orders = cfg.max_orders_per_hour;
        let orders_ok = run.orders_used.saturating_add(slots) <= max_orders;
        self.tr.check(
            "limit.order_rate",
            orders_ok,
            format!("{} order(s) in the rolling hour (incl. this decision) + {slots} needed vs max {max_orders}", run.orders_used),
        );
        if !orders_ok {
            return Err(format!(
                "limit.order_rate: {} used + {slots} needed > {max_orders} per hour",
                run.orders_used
            ));
        }
        let cap_qty = (min_room / unit).min(r.desired_qty);
        let qty = round_within(r.asset, cap_qty, cap_qty);
        if qty <= 0.0 {
            return Err(format!(
                "{}: room {min_room:.2} ({binding}) is below one lot",
                r.asset.symbol
            ));
        }
        Ok(Fit {
            qty,
            unit,
            clipped: qty < r.desired_qty - 1e-12 * r.desired_qty.max(1.0),
        })
    }

    fn book_apply(run: &mut Run, leg: &Leg, unit: f64) {
        let notional = leg.qty * unit;
        run.book.apply(&leg.symbol, leg.side, notional);
        run.turnover_used += notional;
        run.orders_used += 1;
    }

    pub(crate) fn run(mut self) -> Result<Plan, Stop> {
        let eng: &'a RiskEngine = self.eng;
        let cfg = &eng.cfg;
        let s = self.signal;
        let now = self.now;

        // 1. Mode ----------------------------------------------------------------------------
        match self.st.mode {
            TradingMode::Halted => {
                return Err(self.tr.fail(
                    "mode",
                    format!("halted ({}): no intents allowed", self.st.mode_reason),
                ))
            }
            TradingMode::ReduceOnly if s.direction == Direction::Bullish => {
                return Err(self.tr.fail(
                    "mode",
                    format!(
                        "reduce_only ({}): a bullish signal would Increase",
                        self.st.mode_reason
                    ),
                ))
            }
            m => self.tr.pass(
                "mode",
                format!("{m:?}: only Reduce/Unwind survive in ReduceOnly"),
            ),
        }

        // inputs sanity
        if !(s.confidence.is_finite() && (0.0..=1.0).contains(&s.confidence)) {
            return Err(self.tr.fail(
                "inputs",
                format!("signal confidence {} is not within [0, 1]", s.confidence),
            ));
        }
        if !self
            .pf
            .base_currency
            .eq_ignore_ascii_case(eng.universe.base_currency())
        {
            return Err(self.tr.fail(
                "inputs",
                format!(
                    "portfolio base currency {} != universe base {}",
                    self.pf.base_currency,
                    eng.universe.base_currency()
                ),
            ));
        }
        if !self.pf.cash.is_finite() {
            return Err(self.tr.fail("inputs", "portfolio cash is not finite"));
        }
        let book = match Book::new(self.pf, s.event_id) {
            Ok(b) => b,
            Err(e) => return Err(self.tr.fail("inputs", e)),
        };
        self.tr.pass(
            "inputs",
            format!(
                "equity {:.2}, cash {:.2}, confidence {:.3}",
                self.pf.equity, self.pf.cash, s.confidence
            ),
        );

        // 2. Staleness -----------------------------------------------------------------------
        let age = (now - s.created_at).num_seconds();
        let max_age = match s.urgency {
            Urgency::Urgent => cfg.max_signal_age_secs_urgent,
            Urgency::Normal => cfg.max_signal_age_secs_normal,
        };
        if age < -(cfg.max_clock_skew_secs as i64) {
            return Err(self.tr.fail(
                "staleness",
                format!("signal created {}s in the future", -age),
            ));
        }
        if age > max_age as i64 {
            return Err(self.tr.fail(
                "staleness",
                format!("signal age {age}s > {max_age}s ({:?})", s.urgency),
            ));
        }
        self.tr.pass(
            "staleness",
            format!("signal age {age}s <= {max_age}s ({:?})", s.urgency),
        );

        // 3. Idempotency ---------------------------------------------------------------------
        let key = (s.event_id, s.symbol.clone(), s.event_state, s.direction);
        if self.st.has_seen(&key) {
            return Err(self.tr.fail(
                "idempotency",
                format!(
                    "already acted on ({}, {}, {:?}, {:?})",
                    s.event_id, s.symbol, s.event_state, s.direction
                ),
            ));
        }
        self.tr.pass(
            "idempotency",
            "first time this (event, symbol, state, direction) is seen",
        );

        // 4. Asset and quote -----------------------------------------------------------------
        let Some(asset) = eng.universe.get(&s.symbol) else {
            return Err(self
                .tr
                .fail("asset", format!("{} is not in the universe", s.symbol)));
        };
        if !asset.tradeable {
            return Err(self
                .tr
                .fail("asset", format!("{} is not tradeable", s.symbol)));
        }
        let priced = match self.prices().price(asset) {
            Ok(p) => p,
            Err(e) => return Err(self.tr.fail("quote", e)),
        };
        self.tr.pass(
            "quote",
            format!(
                "{} ref {:.6} {} (x{:.6} fx = {:.6} {}), quote at {}, venue {:?} {}",
                asset.symbol,
                priced.reference,
                asset.currency,
                priced.fx,
                priced.unit_base(),
                eng.universe.base_currency(),
                priced.quote_at,
                asset.venue,
                if priced.status.open { "open" } else { "closed" }
            ),
        );

        // 5. State policy --------------------------------------------------------------------
        let Some(policy) = cfg.state.for_state(s.event_state) else {
            return Err(self.tr.fail(
                "state_policy",
                "event is Debunked: signals on debunked events are never traded",
            ));
        };
        if s.confidence < policy.min_confidence {
            return Err(self.tr.fail(
                "state_policy",
                format!(
                    "confidence {:.3} < min {:.3} for {:?}",
                    s.confidence, policy.min_confidence, s.event_state
                ),
            ));
        }
        if s.direction == Direction::Bullish && !policy.allow_increase {
            return Err(self.tr.fail(
                "state_policy",
                format!("{:?} events may not be increased", s.event_state),
            ));
        }
        self.tr.pass(
            "state_policy",
            format!(
                "{:?}: confidence {:.3} >= {:.3}; max_reduce_fraction {:.2}, allow_increase {}, max_increase_weight {:.3}",
                s.event_state, s.confidence, policy.min_confidence, policy.max_reduce_fraction, policy.allow_increase, policy.max_increase_weight
            ),
        );

        let mut run = Run {
            book,
            turnover_used: self.st.turnover_today(now),
            orders_used: self.st.orders_last_hour(),
            legs: vec![],
            modified: false,
        };
        run.book.set_value(
            &asset.symbol,
            self.pf.quantity(&asset.symbol) * priced.unit_base(),
        );
        let sched = self.not_before(priced.status);

        // 6./7. Sizing and limits ------------------------------------------------------------
        let primary = match s.direction {
            Direction::Bearish => {
                let held = self.pf.quantity(&asset.symbol);
                if !(held.is_finite() && held > 0.0) {
                    return Err(self.tr.fail(
                        "sizing",
                        format!(
                            "no long position in {} to reduce (shorting disabled)",
                            asset.symbol
                        ),
                    ));
                }
                let backing = cfg.credibility_sizing.factor(s.event_credibility);
                let raw = reduce_quantity(held, policy.max_reduce_fraction, s.confidence) * backing;
                let qty = round_within(asset, raw, held);
                if qty <= 0.0 {
                    return Err(self.tr.fail(
                        "sizing",
                        format!(
                            "reduce {raw:.8} of {held} {} rounds to zero (lot {}, min {})",
                            asset.symbol, asset.lot_size, asset.min_qty
                        ),
                    ));
                }
                self.tr.pass(
                    "sizing",
                    format!("reduce {qty} of {held} {} = held {held} x fraction {:.2} x confidence {:.3} x backing {backing:.2} (raw {raw:.8})", asset.symbol, policy.max_reduce_fraction, s.confidence),
                );
                self.tr.pass(
                    "limits",
                    "exempt: a reduction lowers exposure and is never throttled or clipped",
                );
                Leg {
                    symbol: asset.symbol.clone(),
                    side: Side::Sell,
                    qty,
                    kind: IntentKind::Reduce,
                    urgency: s.urgency,
                    priced,
                    not_before: None,
                }
            }
            Direction::Bullish => {
                let band = self.band(s.urgency);
                let backing = cfg.credibility_sizing.factor(s.event_credibility);
                let value =
                    increase_value(self.pf.equity, policy.max_increase_weight, s.confidence)
                        * backing;
                let worst_unit = priced.unit_base() * (1.0 + band);
                let want = value / worst_unit;
                let desired = round_within(asset, want, want);
                if desired <= 0.0 {
                    return Err(self.tr.fail(
                        "sizing",
                        format!("target value {value:.2} at {worst_unit:.6}/unit rounds to zero lots of {}", asset.symbol),
                    ));
                }
                let cash_room =
                    (self.pf.cash - cfg.cash_reserve_fraction * self.pf.equity).max(0.0);
                self.tr.pass(
                    "sizing",
                    format!(
                        "buy up to {desired} {} = {:.3}% target weight x confidence {:.3} x backing {backing:.2} x equity {:.2} = {value:.2}; cash available {cash_room:.2} after {:.1}% reserve",
                        asset.symbol, policy.max_increase_weight * 100.0, s.confidence, self.pf.equity, cfg.cash_reserve_fraction * 100.0
                    ),
                );
                let req = Req {
                    asset,
                    priced: &priced,
                    side: Side::Buy,
                    desired_qty: desired,
                    band,
                    budget: Some(("sizing.cash", cash_room)),
                };
                let fit = match self.fit(&run, &req, 1) {
                    Ok(f) => f,
                    Err(e) => return Err(self.tr.fail("limits", e)),
                };
                if fit.clipped {
                    run.modified = true;
                    self.tr.note(format!(
                        "limits: {} quantity clipped from {desired} to {}",
                        asset.symbol, fit.qty
                    ));
                }
                let leg = Leg {
                    symbol: asset.symbol.clone(),
                    side: Side::Buy,
                    qty: fit.qty,
                    kind: IntentKind::Increase,
                    urgency: s.urgency,
                    priced,
                    not_before: None,
                };
                Self::book_apply(&mut run, &leg, fit.unit);
                self.tr.pass(
                    "limits",
                    format!(
                        "{} buy {} fits all limits (clipped: {})",
                        asset.symbol, fit.qty, fit.clipped
                    ),
                );
                leg
            }
        };
        let mut primary = primary;
        if primary.is_risk_reducing() {
            run.turnover_used += primary.notional();
            run.orders_used += 1;
        }

        // 8. Cooldown ------------------------------------------------------------------------
        if let Some(why) = self.cooldown_hit(&primary.symbol, primary.side) {
            return Err(self.tr.fail("cooldown", why));
        }
        self.tr.pass(
            "cooldown",
            format!(
                "no opposite trade on {} within {}h (or event Confirmed)",
                primary.symbol, cfg.cooldown_hours
            ),
        );

        // 10a. Calendar (computed before rotation because rotation is timed after the reduction)
        let primary_nb = match sched {
            Ok(nb) => nb,
            Err(e) => return Err(self.tr.fail("calendar", e)),
        };
        primary.not_before = primary_nb;
        run.legs.push(primary.clone());

        // 9. Rotation ------------------------------------------------------------------------
        if s.direction == Direction::Bearish {
            self.rotate(&mut run, &primary, s.event_state);
        } else {
            self.tr.pass("rotation", "not applicable: bullish signal");
        }

        // 10. Calendar and hedge -------------------------------------------------------------
        match primary_nb {
            None => self.tr.pass(
                "calendar",
                format!("{:?} is open: executes immediately", asset.venue),
            ),
            Some(t) => self.tr.pass(
                "calendar",
                format!("{:?} closed or past cut-off: not_before {t}", asset.venue),
            ),
        }
        if s.direction == Direction::Bearish {
            self.hedge(&mut run, &primary, asset, s.event_state);
        } else {
            self.tr.pass("hedge", "not applicable: bullish signal");
        }

        Ok(Plan {
            legs: run.legs,
            modified: run.modified,
        })
    }

    /// Rule 9: park part of the proceeds in the configured safe havens.
    fn rotate(&mut self, run: &mut Run, red: &Leg, state: EventState) {
        let eng: &'a RiskEngine = self.eng;
        let cfg = &eng.cfg;
        let s = self.signal;
        if !state.at_least(EventState::Developing) {
            self.tr.pass(
                "rotation",
                format!("skipped: {state:?} is below Developing"),
            );
            return;
        }
        if self.st.mode != TradingMode::Normal {
            self.tr.pass(
                "rotation",
                format!("skipped: mode {:?} forbids Rotate", self.st.mode),
            );
            return;
        }
        let key = catalyst_key(s.catalyst);
        let Some(targets) = cfg.rotation.get(key).filter(|t| !t.is_empty()) else {
            self.tr.pass(
                "rotation",
                format!("skipped: no rotation configured for catalyst {key}"),
            );
            return;
        };
        let proceeds = red.notional();
        self.tr.pass(
            "rotation",
            format!(
                "catalyst {key}: {} target(s), proceeds {proceeds:.2}",
                targets.len()
            ),
        );
        let red_ready = red.not_before.unwrap_or(self.now);
        for t in targets {
            let name = format!("rotation.{}", t.symbol);
            let Some(asset) = eng.universe.get(&t.symbol) else {
                self.tr.check(name, false, "not in universe");
                run.modified = true;
                continue;
            };
            if !asset.tradeable || t.symbol == red.symbol {
                self.tr
                    .check(name, false, "not tradeable or same as the reduced asset");
                run.modified = true;
                continue;
            }
            if let Some(why) = self.cooldown_hit(&t.symbol, Side::Buy) {
                self.tr.check(name, false, format!("cooldown: {why}"));
                run.modified = true;
                continue;
            }
            let priced = match self.prices().price(asset) {
                Ok(p) => p,
                Err(e) => {
                    self.tr.check(name, false, format!("no usable price: {e}"));
                    run.modified = true;
                    continue;
                }
            };
            let vnb = match self.not_before(priced.status) {
                Ok(nb) => nb,
                Err(e) => {
                    self.tr.check(name, false, e);
                    run.modified = true;
                    continue;
                }
            };
            let ready = vnb.unwrap_or(self.now).max(red_ready);
            let delay = crate::engine::add_secs(ready, cfg.rotation_delay_secs);
            let not_before = (delay > self.now).then_some(delay);
            if let Some(nb) = not_before {
                if nb - self.now > Duration::days(i64::from(cfg.max_schedule_days)) {
                    self.tr.check(
                        name,
                        false,
                        "rotation would be scheduled beyond max_schedule_days",
                    );
                    run.modified = true;
                    continue;
                }
            }
            let band = self.band(Urgency::Normal);
            let budget = proceeds * t.fraction;
            let worst_unit = priced.unit_base() * (1.0 + band);
            let want = budget / worst_unit;
            let desired = round_within(asset, want, want);
            if desired <= 0.0 {
                self.tr.check(
                    name,
                    false,
                    format!("budget {budget:.2} is below one lot of {}", asset.symbol),
                );
                run.modified = true;
                continue;
            }
            // Post-reduction book: the sale lowers the reduced asset's exposure before the buy.
            let req = Req {
                asset,
                priced: &priced,
                side: Side::Buy,
                desired_qty: desired,
                band,
                budget: Some(("rotation.budget", budget)),
            };
            match self.fit(run, &req, 1) {
                Ok(fit) => {
                    if fit.clipped {
                        run.modified = true;
                        self.tr.note(format!(
                            "rotation: {} clipped from {desired} to {}",
                            asset.symbol, fit.qty
                        ));
                    }
                    let leg = Leg {
                        symbol: asset.symbol.clone(),
                        side: Side::Buy,
                        qty: fit.qty,
                        kind: IntentKind::Rotate,
                        urgency: Urgency::Normal,
                        priced,
                        not_before,
                    };
                    Self::book_apply(run, &leg, fit.unit);
                    self.tr.pass(
                        name,
                        format!(
                            "rotate {} {} with {:.0}% of proceeds (not_before {:?})",
                            fit.qty,
                            asset.symbol,
                            t.fraction * 100.0,
                            not_before
                        ),
                    );
                    run.legs.push(leg);
                }
                Err(e) => {
                    run.modified = true;
                    self.tr.check(name, false, format!("dropped: {e}"));
                    self.tr
                        .note(format!("rotation into {} dropped: {e}", asset.symbol));
                }
            }
        }
    }

    /// Rule 10b: when the asset's market is closed, short its proxy now and lift the hedge when it opens.
    fn hedge(&mut self, run: &mut Run, red: &Leg, asset: &Asset, state: EventState) {
        let eng: &'a RiskEngine = self.eng;
        let cfg = &eng.cfg;
        if red.priced.status.open {
            self.tr
                .pass("hedge", format!("not needed: {:?} is open", asset.venue));
            return;
        }
        if !cfg.allow_short_hedges {
            self.tr.pass("hedge", "skipped: allow_short_hedges = false");
            return;
        }
        if !state.at_least(EventState::Developing) {
            self.tr
                .pass("hedge", format!("skipped: {state:?} is below Developing"));
            return;
        }
        if self.st.mode != TradingMode::Normal {
            self.tr.pass(
                "hedge",
                format!("skipped: mode {:?} forbids Hedge", self.st.mode),
            );
            return;
        }
        let Some(proxy_cfg) = &asset.hedge_proxy else {
            self.tr.pass(
                "hedge",
                format!("skipped: {} has no hedge proxy", asset.symbol),
            );
            return;
        };
        let Some(proxy) = eng.universe.get(&proxy_cfg.symbol).filter(|p| p.tradeable) else {
            self.tr.check(
                "hedge",
                false,
                format!("proxy {} missing or not tradeable", proxy_cfg.symbol),
            );
            return;
        };
        if !(proxy_cfg.beta.is_finite() && proxy_cfg.beta > 0.0) {
            self.tr.check(
                "hedge",
                false,
                format!("proxy beta {} invalid", proxy_cfg.beta),
            );
            return;
        }
        let priced = match self.prices().price(proxy) {
            Ok(p) => p,
            Err(e) => {
                self.tr
                    .check("hedge", false, format!("proxy has no usable price: {e}"));
                run.modified = true;
                return;
            }
        };
        if !priced.status.open {
            self.tr.check(
                "hedge",
                false,
                format!("proxy venue {:?} is closed too", proxy.venue),
            );
            run.modified = true;
            return;
        }
        let value = red.notional() * cfg.hedge_ratio * proxy_cfg.beta;
        let want = value / priced.unit_base();
        let desired = round_within(proxy, want, want);
        if desired <= 0.0 {
            self.tr.check(
                "hedge",
                false,
                format!(
                    "hedge value {value:.2} rounds to zero lots of {}",
                    proxy.symbol
                ),
            );
            run.modified = true;
            return;
        }
        let band = self.band(self.signal.urgency);
        let req = Req {
            asset: proxy,
            priced: &priced,
            side: Side::Sell,
            desired_qty: desired,
            band,
            budget: None,
        };
        match self.fit(run, &req, 2) {
            Ok(fit) => {
                if fit.clipped {
                    run.modified = true;
                    self.tr.note(format!(
                        "hedge: {} clipped from {desired} to {}",
                        proxy.symbol, fit.qty
                    ));
                }
                let hedge = Leg {
                    symbol: proxy.symbol.clone(),
                    side: Side::Sell,
                    qty: fit.qty,
                    kind: IntentKind::Hedge,
                    urgency: self.signal.urgency,
                    priced,
                    not_before: None,
                };
                Self::book_apply(run, &hedge, fit.unit);
                // The lift is a buy-to-cover: it only lowers risk, so it needs no room, just an order slot.
                let unwind = Leg {
                    symbol: proxy.symbol.clone(),
                    side: Side::Buy,
                    qty: fit.qty,
                    kind: IntentKind::Unwind,
                    urgency: Urgency::Normal,
                    priced,
                    not_before: red.not_before,
                };
                run.orders_used += 1;
                run.turnover_used += unwind.notional();
                self.tr.pass(
                    "hedge",
                    format!(
                        "sell {} {} now (value {value:.2} = reduction {:.2} x ratio {:.2} x beta {:.2}); buy back at not_before {:?}",
                        fit.qty, proxy.symbol, red.notional(), cfg.hedge_ratio, proxy_cfg.beta, red.not_before
                    ),
                );
                run.legs.push(hedge);
                run.legs.push(unwind);
            }
            Err(e) => {
                run.modified = true;
                self.tr.check("hedge", false, format!("dropped: {e}"));
                self.tr
                    .note(format!("hedge in {} dropped: {e}", proxy.symbol));
            }
        }
    }
}
