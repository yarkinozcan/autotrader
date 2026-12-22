//! The fast breakout strategy, live (paper): builds minute bars from real-time prices, buys on
//! breakouts and sells with a trailing stop, within its own budget. See [`crate::momentum`].

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use at_core::{
    new_id, AssetUniverse, ExecutionReport, IntentKind, MarketData, OrderIntent, Side, Timestamp,
    Urgency,
};
use chrono::{Duration, NaiveDate};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::momentum::{entry_signal, trail_fraction, BacktestSummary, Bar, Bars, MomentumConfig};
use crate::pipeline::Pipeline;

const STRATEGY: &str = "fast breakout";
const MAX_TRADES_KEPT: usize = 300;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OpenPos {
    pub qty: f64,
    pub entry_price: f64,
    pub entry_at: Timestamp,
    pub peak: f64,
    pub trail: f64,
    /// What the coins cost including the buy fee (base currency).
    pub cost: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ClosedTrade {
    pub symbol: String,
    pub qty: f64,
    pub entry_price: f64,
    pub exit_price: f64,
    pub entry_at: Timestamp,
    pub exit_at: Timestamp,
    /// Net of both fees (base currency).
    pub pnl: f64,
    pub pct: f64,
    pub reason: String,
}

/// Everything saved between restarts (`momentum.json`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct MomentumState {
    pub positions: BTreeMap<String, OpenPos>,
    pub cooldown_until: BTreeMap<String, Timestamp>,
    pub day: Option<NaiveDate>,
    pub day_pnl: f64,
    pub trades: Vec<ClosedTrade>,
    pub gate_ok: bool,
    pub gate_reason: String,
    pub backtest_text: String,
    pub backtest_at: Option<Timestamp>,
    /// Last finished minute already checked for a buy, per coin.
    pub last_checked_minute: BTreeMap<String, i64>,
}

pub struct MomentumTrader {
    cfg: MomentumConfig,
    universe: Arc<AssetUniverse>,
    pipeline: Arc<Pipeline>,
    state: Mutex<MomentumState>,
    bars: Mutex<BTreeMap<String, Bars>>,
}

enum Action {
    Sell {
        symbol: String,
        qty: f64,
        bid: f64,
        why: String,
    },
    Buy {
        symbol: String,
        qty: f64,
        ask: f64,
        trail: f64,
        why: String,
    },
}

impl MomentumTrader {
    pub fn new(cfg: MomentumConfig, universe: Arc<AssetUniverse>, pipeline: Arc<Pipeline>) -> Self {
        let cap = cfg.warmup_bars() * 3;
        let bars = cfg
            .symbols
            .iter()
            .map(|s| (s.symbol.clone(), Bars::new(cap)))
            .collect();
        MomentumTrader {
            cfg,
            universe,
            pipeline,
            state: Mutex::new(MomentumState {
                gate_reason: "waiting for the history test".into(),
                ..Default::default()
            }),
            bars: Mutex::new(bars),
        }
    }

    pub fn config(&self) -> &MomentumConfig {
        &self.cfg
    }

    fn st(&self) -> std::sync::MutexGuard<'_, MomentumState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn restore(&self, mut state: MomentumState) {
        // The test is re-run after every start; trade only once it passes again.
        state.gate_ok = false;
        state.gate_reason = "waiting for the history test".into();
        *self.st() = state;
    }

    pub fn snapshot(&self) -> MomentumState {
        self.st().clone()
    }

    /// Load recent finished minutes so the rules can decide right away.
    pub fn seed_bars(&self, symbol: &str, history: &[Bar]) {
        if let Some(b) = self
            .bars
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_mut(symbol)
        {
            b.seed(history);
        }
    }

    pub fn set_backtest(&self, summary: &BacktestSummary, now: Timestamp) {
        let mut st = self.st();
        st.gate_ok = !self.cfg.require_profitable_backtest || summary.passes;
        st.gate_reason = summary.verdict.clone();
        st.backtest_text = summary.text.clone();
        st.backtest_at = Some(now);
    }

    pub fn set_gate_error(&self, why: String) {
        let mut st = self.st();
        st.gate_ok = false;
        st.gate_reason = why;
    }

    /// Current bid/ask gap per coin (half, in bps), for the history test's costs.
    pub fn live_half_spreads(&self) -> BTreeMap<String, f64> {
        let md = &self.pipeline.market_data;
        self.cfg
            .symbols
            .iter()
            .filter_map(|s| {
                let q = md.quote(&s.symbol)?;
                let (b, a) = (q.bid?, q.ask?);
                (b > 0.0 && a > b).then(|| (s.symbol.clone(), 10_000.0 * (a - b) / (a + b)))
            })
            .collect()
    }

    /// One pass: update bars, manage stops, look for breakouts, trade.
    pub async fn tick(&self) {
        let now = self.pipeline.clock.now();
        let now_s = now.timestamp();
        let md = self.pipeline.market_data.clone();
        // 1. Minute bars from fresh prices.
        {
            let mut bars = self.bars.lock().unwrap_or_else(|e| e.into_inner());
            for s in &self.cfg.symbols {
                if let (Some(q), Some(b)) = (md.quote(&s.symbol), bars.get_mut(&s.symbol)) {
                    if now - q.at < Duration::seconds(60) {
                        b.update(q.at.timestamp(), q.mid());
                    }
                }
            }
        }
        let Some(snap) = self.pipeline.portfolio().await else {
            return;
        };
        let mut actions = Vec::new();
        {
            let mut st = self.st();
            if st.day != Some(now.date_naive()) {
                st.day = Some(now.date_naive());
                st.day_pnl = 0.0;
            }
            // 2. Coins sold by something else (e.g. a news decision) are no longer ours.
            let syms: Vec<String> = st.positions.keys().cloned().collect();
            for sym in syms {
                let held = snap.position(&sym).map_or(0.0, |p| p.quantity.max(0.0));
                let pos = st.positions.get_mut(&sym).expect("listed");
                if pos.qty > held + 1e-12 {
                    let keep = held / pos.qty;
                    pos.cost *= keep;
                    pos.qty = held;
                    if held <= 0.0 {
                        st.positions.remove(&sym);
                        tracing::info!(symbol = %sym, "fast breakout: position was sold elsewhere; forgotten");
                    }
                }
            }
            // 3. Trailing stops and time limit.
            for (sym, pos) in st.positions.iter_mut() {
                let Some(q) = md.quote(sym) else { continue };
                if now - q.at > Duration::seconds(60) {
                    continue;
                }
                let bid = q.bid.unwrap_or(q.last);
                pos.peak = pos.peak.max(q.mid());
                let stop = pos.peak * (1.0 - pos.trail);
                let why = if bid <= stop {
                    Some(format!(
                        "trailing stop: {bid:.6} fell {:.2}% below the peak {:.6}",
                        100.0 * (1.0 - bid / pos.peak),
                        pos.peak
                    ))
                } else if now - pos.entry_at >= Duration::hours(self.cfg.max_hold_hours) {
                    Some(format!("held {}h (time limit)", self.cfg.max_hold_hours))
                } else {
                    None
                };
                if let Some(why) = why {
                    actions.push(Action::Sell {
                        symbol: sym.clone(),
                        qty: pos.qty,
                        bid,
                        why,
                    });
                }
            }
            // 4. Breakouts.
            let budget = snap.equity.max(0.0) * self.cfg.budget_fraction;
            let paused_for_today = st.day_pnl <= -self.cfg.daily_loss_limit * budget;
            if st.gate_ok && !paused_for_today && !self.pipeline.kill_switch().is_active() {
                let slice = budget / self.cfg.symbols.len() as f64;
                let mut cash = snap.cash;
                let bars = self.bars.lock().unwrap_or_else(|e| e.into_inner());
                for s in &self.cfg.symbols {
                    if st.positions.contains_key(&s.symbol)
                        || st.cooldown_until.get(&s.symbol).is_some_and(|t| *t > now)
                    {
                        continue;
                    }
                    let Some(b) = bars.get(&s.symbol) else {
                        continue;
                    };
                    let fin = b.finished(now_s);
                    let Some(last) = fin.last() else { continue };
                    if st.last_checked_minute.get(&s.symbol) == Some(&last.t) {
                        continue;
                    }
                    st.last_checked_minute.insert(s.symbol.clone(), last.t);
                    // Only act on a minute that just ended (not on stale bars after a gap).
                    if now_s - (last.t + 60) > 90 {
                        continue;
                    }
                    let Some(why) = entry_signal(fin, &self.cfg) else {
                        continue;
                    };
                    let (Some(q), Some(asset)) =
                        (md.quote(&s.symbol), self.universe.get(&s.symbol))
                    else {
                        continue;
                    };
                    let ask = q.ask.unwrap_or(q.last);
                    let qty = asset.round_qty(slice / ask);
                    if qty <= 0.0 || qty * ask * 1.01 > cash {
                        continue;
                    }
                    cash -= qty * ask * 1.01;
                    actions.push(Action::Buy {
                        symbol: s.symbol.clone(),
                        qty,
                        ask,
                        trail: trail_fraction(fin, &self.cfg),
                        why,
                    });
                }
            }
        }
        // 5. Trade (outside the locks).
        for a in actions {
            match a {
                Action::Sell {
                    symbol,
                    qty,
                    bid,
                    why,
                } => {
                    let report = self.send(&symbol, Side::Sell, qty, bid, &why).await;
                    let (filled, px, fee) = fills(report.as_ref());
                    if filled <= 0.0 {
                        continue;
                    }
                    let mut st = self.st();
                    let Some(pos) = st.positions.get(&symbol).cloned() else {
                        continue;
                    };
                    let share = (filled / pos.qty).min(1.0);
                    let cost = pos.cost * share;
                    let pnl = filled * px - fee - cost;
                    st.day_pnl += pnl;
                    st.trades.push(ClosedTrade {
                        symbol: symbol.clone(),
                        qty: filled,
                        entry_price: pos.entry_price,
                        exit_price: px,
                        entry_at: pos.entry_at,
                        exit_at: now,
                        pnl,
                        pct: if cost > 0.0 { pnl / cost } else { 0.0 },
                        reason: why,
                    });
                    if st.trades.len() > MAX_TRADES_KEPT {
                        st.trades.remove(0);
                    }
                    if share >= 1.0 - 1e-9 {
                        st.positions.remove(&symbol);
                        st.cooldown_until.insert(
                            symbol.clone(),
                            now + Duration::minutes(self.cfg.cooldown_minutes),
                        );
                    } else if let Some(p) = st.positions.get_mut(&symbol) {
                        p.qty -= filled;
                        p.cost -= cost;
                    }
                    tracing::info!(symbol = %symbol, pnl = format!("{pnl:.2}"), "fast breakout: sold");
                }
                Action::Buy {
                    symbol,
                    qty,
                    ask,
                    trail,
                    why,
                } => {
                    let report = self.send(&symbol, Side::Buy, qty, ask, &why).await;
                    let (filled, px, fee) = fills(report.as_ref());
                    if filled <= 0.0 {
                        continue;
                    }
                    self.st().positions.insert(
                        symbol.clone(),
                        OpenPos {
                            qty: filled,
                            entry_price: px,
                            entry_at: now,
                            peak: px,
                            trail,
                            cost: filled * px + fee,
                        },
                    );
                    tracing::info!(symbol = %symbol, qty = filled, price = px, "fast breakout: bought");
                }
            }
        }
    }

    async fn send(
        &self,
        symbol: &str,
        side: Side,
        qty: f64,
        px: f64,
        why: &str,
    ) -> Option<ExecutionReport> {
        let now = self.pipeline.clock.now();
        let intent = OrderIntent {
            id: new_id(),
            decision_id: new_id(),
            signal_id: None,
            event_id: None,
            created_at: now,
            symbol: symbol.to_string(),
            side,
            quantity: qty,
            kind: if side == Side::Buy {
                IntentKind::Increase
            } else {
                IntentKind::Reduce
            },
            urgency: Urgency::Normal,
            reference_price: px,
            // Protection band: never more than 1% worse than the price seen.
            limit_price: Some(if side == Side::Buy {
                px * 1.01
            } else {
                px * 0.99
            }),
            not_before: None,
            expires_at: now + Duration::minutes(2),
        };
        let reason = format!(
            "{} {symbol}: {why}",
            if side == Side::Buy { "buy" } else { "sell" }
        );
        self.pipeline
            .submit_strategy_order(STRATEGY, reason, intent)
            .await
    }

    /// Dashboard data.
    pub fn status_json(&self, equity: f64) -> serde_json::Value {
        let st = self.st();
        let md = &self.pipeline.market_data;
        let now = self.pipeline.clock.now();
        let positions: Vec<_> = st
            .positions
            .iter()
            .map(|(sym, p)| {
                let px = md.quote(sym).map_or(p.entry_price, |q| q.mid());
                json!({
                    "symbol": sym, "qty": p.qty, "entry": p.entry_price, "now": px,
                    "stop": p.peak * (1.0 - p.trail), "peak": p.peak,
                    "pnl_pct": px / p.entry_price - 1.0,
                    "minutes": (now - p.entry_at).num_minutes(),
                })
            })
            .collect();
        let today = now.date_naive();
        let trades_today = st
            .trades
            .iter()
            .filter(|t| t.exit_at.date_naive() == today)
            .count();
        let total_pnl: f64 = st.trades.iter().map(|t| t.pnl).sum();
        let wins = st.trades.iter().filter(|t| t.pnl > 0.0).count();
        let recent: Vec<_> = st.trades.iter().rev().take(15).collect();
        json!({
            "enabled": true,
            "trading": st.gate_ok,
            "gate": st.gate_reason,
            "budget": equity * self.cfg.budget_fraction,
            "budget_fraction": self.cfg.budget_fraction,
            "symbols": self.cfg.symbols.iter().map(|s| &s.symbol).collect::<Vec<_>>(),
            "positions": positions,
            "today_pnl": st.day_pnl,
            "trades_today": trades_today,
            "trades_total": st.trades.len(),
            "win_rate": if st.trades.is_empty() { 0.0 } else { wins as f64 / st.trades.len() as f64 },
            "total_pnl": total_pnl,
            "recent": recent,
            "backtest": st.backtest_text,
            "backtest_at": st.backtest_at,
        })
    }
}

/// (quantity filled, average price, fees) from an execution report.
fn fills(report: Option<&ExecutionReport>) -> (f64, f64, f64) {
    let Some(r) = report else {
        return (0.0, 0.0, 0.0);
    };
    let q: f64 = r.fills.iter().map(|f| f.quantity).sum();
    if q <= 0.0 {
        return (0.0, 0.0, 0.0);
    }
    let px = r.fills.iter().map(|f| f.quantity * f.price).sum::<f64>() / q;
    let fee = r.fills.iter().map(|f| f.fee).sum();
    (q, px, fee)
}
