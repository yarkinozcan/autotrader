//! Fast breakout strategy ("momentum"): rules, history download and the history test.
//!
//! Rules, on one-minute bars built from real-time prices:
//! * **Buy** when the last finished minute closes above the highest price of the previous
//!   `lookback_minutes` (by at least `breakout_buffer`) while the short-term average is above the
//!   long-term average (the market is already trending up).
//! * **Sell** with a trailing stop: when the price falls `trail` below its highest point since
//!   the buy. `trail` follows how jumpy the coin is (ATR), within [`trail_min`, `trail_max`].
//!   Also sell after `max_hold_hours`.
//! * After a sale, wait `cooldown_minutes` before buying that coin again.
//!
//! Each coin gets an equal, fixed slice of the strategy's budget. The history test runs exactly
//! these rules over minute history with realistic costs (fee + half the bid/ask gap + slippage,
//! on every buy and every sell), and the live strategy only opens new trades while the test over
//! the last `backtest_days` is profitable after costs.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use at_core::{HttpClient, Timestamp};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// One coin the strategy trades.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MomentumSymbol {
    /// Symbol in the app's universe, e.g. "BTCTRY".
    pub symbol: String,
    /// BtcTurk pair for minute history, e.g. "BTCTRY".
    pub pair: String,
}

/// `[momentum]`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct MomentumConfig {
    pub enabled: bool,
    pub symbols: Vec<MomentumSymbol>,
    /// Share of total equity the strategy may use, split equally between its coins.
    pub budget_fraction: f64,
    pub lookback_minutes: usize,
    pub breakout_buffer: f64,
    pub fast_minutes: usize,
    pub slow_minutes: usize,
    pub atr_minutes: usize,
    pub trail_atr_mult: f64,
    pub trail_min: f64,
    pub trail_max: f64,
    pub max_hold_hours: i64,
    pub cooldown_minutes: i64,
    /// Stop opening trades for the rest of the day after losing this share of the budget today.
    pub daily_loss_limit: f64,
    /// How often prices are checked.
    pub eval_secs: u64,
    /// History test length, and the costs it assumes per buy and per sell (basis points).
    pub backtest_days: i64,
    pub fee_bps: f64,
    pub slippage_bps: f64,
    /// Half the bid/ask gap assumed when the live gap is unknown.
    pub half_spread_bps: f64,
    /// Only open trades while the history test is profitable after costs.
    pub require_profitable_backtest: bool,
    /// ... with at least this profit factor (gross wins / gross losses) ...
    pub min_profit_factor: f64,
    /// ... over at least this many test trades.
    pub min_backtest_trades: usize,
    pub history_url: String,
}

impl Default for MomentumConfig {
    fn default() -> Self {
        MomentumConfig {
            enabled: false,
            symbols: Vec::new(),
            budget_fraction: 0.15,
            lookback_minutes: 60,
            breakout_buffer: 0.001,
            fast_minutes: 30,
            slow_minutes: 120,
            atr_minutes: 14,
            trail_atr_mult: 4.0,
            trail_min: 0.012,
            trail_max: 0.04,
            max_hold_hours: 24,
            cooldown_minutes: 30,
            daily_loss_limit: 0.05,
            eval_secs: 5,
            backtest_days: 30,
            fee_bps: 20.0,
            slippage_bps: 5.0,
            half_spread_bps: 10.0,
            require_profitable_backtest: true,
            min_profit_factor: 1.1,
            min_backtest_trades: 10,
            history_url: "https://graph-api.btcturk.com/v1/klines/history".into(),
        }
    }
}

impl MomentumConfig {
    pub fn validate(&self) -> anyhow::Result<()> {
        if !self.enabled {
            return Ok(());
        }
        anyhow::ensure!(!self.symbols.is_empty(), "momentum: no symbols");
        anyhow::ensure!(
            self.budget_fraction > 0.0 && self.budget_fraction <= 0.5,
            "momentum.budget_fraction must be in (0, 0.5]"
        );
        anyhow::ensure!(
            self.lookback_minutes >= 5
                && self.fast_minutes >= 2
                && self.slow_minutes > self.fast_minutes
                && self.atr_minutes >= 2,
            "momentum: window lengths out of range"
        );
        anyhow::ensure!(
            0.0 < self.trail_min && self.trail_min <= self.trail_max && self.trail_max < 0.5,
            "momentum: need 0 < trail_min <= trail_max < 0.5"
        );
        anyhow::ensure!(
            self.eval_secs >= 1 && self.backtest_days >= 3,
            "momentum: eval_secs >= 1 and backtest_days >= 3"
        );
        anyhow::ensure!(
            self.max_hold_hours >= 1 && self.cooldown_minutes >= 0,
            "momentum: max_hold_hours >= 1, cooldown_minutes >= 0"
        );
        Ok(())
    }

    /// Bars needed before the rules can decide.
    pub fn warmup_bars(&self) -> usize {
        self.slow_minutes
            .max(self.lookback_minutes)
            .max(self.atr_minutes)
            + 1
    }

    /// Cost of one buy or one sell, as a fraction.
    pub fn cost_per_side(&self, half_spread_bps: f64) -> f64 {
        (self.fee_bps + self.slippage_bps + half_spread_bps) / 10_000.0
    }
}

/// One-minute bar. `t` = minute start (Unix seconds).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Bar {
    pub t: i64,
    pub o: f64,
    pub h: f64,
    pub l: f64,
    pub c: f64,
}

/// Minute bars for one coin, built from prices as they arrive.
#[derive(Debug, Clone, Default)]
pub struct Bars {
    pub bars: Vec<Bar>,
    cap: usize,
}

impl Bars {
    pub fn new(cap: usize) -> Self {
        Bars {
            bars: Vec::new(),
            cap: cap.max(10),
        }
    }

    /// Add a price at time `ts` (Unix seconds). Late prices for an older minute are ignored.
    pub fn update(&mut self, ts: i64, px: f64) {
        if !(px.is_finite() && px > 0.0) {
            return;
        }
        let minute = ts - ts.rem_euclid(60);
        match self.bars.last_mut() {
            Some(b) if b.t == minute => {
                b.h = b.h.max(px);
                b.l = b.l.min(px);
                b.c = px;
            }
            Some(b) if b.t > minute => {}
            _ => {
                self.bars.push(Bar {
                    t: minute,
                    o: px,
                    h: px,
                    l: px,
                    c: px,
                });
                self.trim();
            }
        }
    }

    /// Load finished bars from history (kept in time order, duplicates replaced).
    pub fn seed(&mut self, history: &[Bar]) {
        let mut map: BTreeMap<i64, Bar> = self.bars.iter().map(|b| (b.t, *b)).collect();
        for b in history {
            map.entry(b.t).or_insert(*b);
        }
        self.bars = map.into_values().collect();
        self.trim();
    }

    fn trim(&mut self) {
        if self.bars.len() > self.cap {
            let extra = self.bars.len() - self.cap;
            self.bars.drain(..extra);
        }
    }

    /// Bars whose minute has ended by `now_ts`.
    pub fn finished(&self, now_ts: i64) -> &[Bar] {
        let n = self
            .bars
            .iter()
            .rposition(|b| b.t + 60 <= now_ts)
            .map_or(0, |i| i + 1);
        &self.bars[..n]
    }
}

fn ema(closes: &[f64], n: usize) -> f64 {
    let k = 2.0 / (n as f64 + 1.0);
    let start = closes.len().saturating_sub(n * 4);
    let mut e = closes[start];
    for c in &closes[start + 1..] {
        e += k * (c - e);
    }
    e
}

fn atr(bars: &[Bar], n: usize) -> f64 {
    let m = bars.len();
    if m < 2 {
        return 0.0;
    }
    let from = m.saturating_sub(n).max(1);
    let trs: Vec<f64> = (from..m)
        .map(|i| {
            let pc = bars[i - 1].c;
            (bars[i].h - bars[i].l)
                .max((bars[i].h - pc).abs())
                .max((bars[i].l - pc).abs())
        })
        .collect();
    trs.iter().sum::<f64>() / trs.len() as f64
}

/// The rule itself, for bar `i` given the averages at that bar. Returns the previous high.
fn breakout_at(bars: &[Bar], i: usize, fast: f64, slow: f64, cfg: &MomentumConfig) -> Option<f64> {
    if i + 1 < cfg.warmup_bars() || fast <= slow {
        return None;
    }
    let prev_high = bars[i - cfg.lookback_minutes..i]
        .iter()
        .map(|b| b.h)
        .fold(f64::MIN, f64::max);
    (bars[i].c > prev_high * (1.0 + cfg.breakout_buffer)).then_some(prev_high)
}

/// Averages over a whole series (one value per bar).
fn ema_series(bars: &[Bar], n: usize) -> Vec<f64> {
    let k = 2.0 / (n as f64 + 1.0);
    let mut out = Vec::with_capacity(bars.len());
    let mut e = bars.first().map_or(0.0, |b| b.c);
    for b in bars {
        e += k * (b.c - e);
        out.push(e);
    }
    out
}

/// Buy signal on finished bars (the last one just closed). Returns a short reason.
pub fn entry_signal(bars: &[Bar], cfg: &MomentumConfig) -> Option<String> {
    let n = bars.len();
    if n < cfg.warmup_bars() {
        return None;
    }
    let last = bars[n - 1];
    // Averages from the recent past only (4x their length is plenty to settle).
    let tail = &bars[n.saturating_sub(cfg.slow_minutes * 4)..];
    let closes: Vec<f64> = tail.iter().map(|b| b.c).collect();
    let fast = ema(&closes, cfg.fast_minutes);
    let slow = ema(&closes, cfg.slow_minutes);
    let prev_high = breakout_at(bars, n - 1, fast, slow, cfg)?;
    Some(format!(
        "broke above its {}-minute high ({:.6} > {:.6}), uptrend ({}-min avg above {}-min)",
        cfg.lookback_minutes, last.c, prev_high, cfg.fast_minutes, cfg.slow_minutes
    ))
}

/// Trailing-stop distance as a fraction of the price.
pub fn trail_fraction(bars: &[Bar], cfg: &MomentumConfig) -> f64 {
    let px = bars.last().map_or(0.0, |b| b.c);
    if px <= 0.0 {
        return cfg.trail_max;
    }
    (cfg.trail_atr_mult * atr(bars, cfg.atr_minutes) / px).clamp(cfg.trail_min, cfg.trail_max)
}

// ---------------------------------------------------------------------------------------------
// History test
// ---------------------------------------------------------------------------------------------

/// One finished test trade (net of costs).
#[derive(Debug, Clone, Copy)]
pub struct TestTrade {
    pub entry_t: i64,
    pub exit_t: i64,
    pub ret: f64,
}

/// Result of the rules on one coin.
#[derive(Debug, Clone, Default)]
pub struct SymbolResult {
    pub symbol: String,
    pub trades: Vec<TestTrade>,
    /// Compounded net return of the coin's slice.
    pub net_return: f64,
    /// Holding the coin for the whole period.
    pub buy_hold: f64,
    pub days: f64,
}

/// Run the breakout rules over finished bars with `cost` per side.
pub fn backtest_symbol(
    symbol: &str,
    bars: &[Bar],
    cfg: &MomentumConfig,
    cost: f64,
) -> SymbolResult {
    let mut res = SymbolResult {
        symbol: symbol.into(),
        ..Default::default()
    };
    let n = bars.len();
    if n < cfg.warmup_bars() + 2 {
        return res;
    }
    res.buy_hold = bars[n - 1].c / bars[0].o - 1.0;
    res.days = (bars[n - 1].t - bars[0].t) as f64 / 86_400.0;
    // (effective entry price, peak, trail, entry time)
    let mut pos: Option<(f64, f64, f64, i64)> = None;
    let mut pending: Option<f64> = None; // trail for an entry at the next open
    let mut cool_until = i64::MIN;
    let mut eq = 1.0;
    let max_hold = cfg.max_hold_hours * 3600;
    let fast = ema_series(bars, cfg.fast_minutes);
    let slow = ema_series(bars, cfg.slow_minutes);
    for i in cfg.warmup_bars()..n {
        let b = bars[i];
        if let Some(trail) = pending.take() {
            pos = Some((b.o * (1.0 + cost), b.o, trail, b.t));
        }
        if let Some((entry, peak, trail, et)) = pos {
            let stop = peak * (1.0 - trail);
            let exit = if b.o <= stop {
                Some(b.o)
            } else if b.l <= stop {
                Some(stop)
            } else if b.t + 60 - et >= max_hold {
                Some(b.c)
            } else {
                None
            };
            if let Some(px) = exit {
                let ret = px * (1.0 - cost) / entry - 1.0;
                eq *= 1.0 + ret;
                res.trades.push(TestTrade {
                    entry_t: et,
                    exit_t: b.t + 60,
                    ret,
                });
                pos = None;
                cool_until = b.t + 60 + cfg.cooldown_minutes * 60;
                continue;
            }
            pos = Some((entry, peak.max(b.h), trail, et));
            continue;
        }
        if b.t + 60 > cool_until
            && i + 1 < n
            && breakout_at(bars, i, fast[i], slow[i], cfg).is_some()
        {
            pending = Some(trail_fraction(&bars[..=i], cfg));
        }
    }
    if let (Some((entry, _, _, et)), Some(last)) = (pos, bars.last()) {
        // Close the open trade at the end of the period.
        let ret = last.c * (1.0 - cost) / entry - 1.0;
        eq *= 1.0 + ret;
        res.trades.push(TestTrade {
            entry_t: et,
            exit_t: last.t + 60,
            ret,
        });
    }
    res.net_return = eq - 1.0;
    res
}

/// "Buy every small rise, sell every small dip": buy when a minute closes higher than the one
/// before, sell when one closes lower. Shown for comparison.
pub fn backtest_tick_chaser(bars: &[Bar], cost: f64) -> (usize, f64) {
    let mut held: Option<f64> = None;
    let mut eq = 1.0;
    let mut trades = 0;
    for w in bars.windows(2) {
        let (prev, cur) = (w[0], w[1]);
        match held {
            None if cur.c > prev.c => held = Some(cur.c * (1.0 + cost)),
            Some(entry) if cur.c < prev.c => {
                eq *= cur.c * (1.0 - cost) / entry;
                trades += 1;
                held = None;
            }
            _ => {}
        }
    }
    (trades, eq - 1.0)
}

/// Combined test over all coins (equal slices).
#[derive(Debug, Clone, Default)]
pub struct BacktestSummary {
    pub results: Vec<SymbolResult>,
    pub total_return: f64,
    pub buy_hold: f64,
    pub trades: usize,
    pub win_rate: f64,
    pub profit_factor: f64,
    pub max_drawdown: f64,
    pub days: f64,
    pub tick_chaser_trades: usize,
    pub tick_chaser_return: f64,
    pub sensitivity: Vec<(usize, f64, f64)>,
    pub passes: bool,
    pub verdict: String,
    pub text: String,
}

/// Run the test over every coin's bars. `half_spread_bps` per symbol (live gap when known).
pub fn backtest(
    data: &BTreeMap<String, Vec<Bar>>,
    half_spread_bps: &BTreeMap<String, f64>,
    cfg: &MomentumConfig,
) -> BacktestSummary {
    let cost_of = |sym: &str| {
        cfg.cost_per_side(
            half_spread_bps
                .get(sym)
                .copied()
                .unwrap_or(cfg.half_spread_bps),
        )
    };
    let mut s = BacktestSummary::default();
    let mut all: Vec<TestTrade> = Vec::new();
    let mut chaser_eq = 0.0;
    for (sym, bars) in data {
        let r = backtest_symbol(sym, bars, cfg, cost_of(sym));
        all.extend(r.trades.iter().copied());
        let (ct, cr) = backtest_tick_chaser(bars, cost_of(sym));
        s.tick_chaser_trades += ct;
        chaser_eq += cr;
        s.days = s.days.max(r.days);
        s.results.push(r);
    }
    let k = s.results.len().max(1) as f64;
    s.total_return = s.results.iter().map(|r| r.net_return).sum::<f64>() / k;
    s.buy_hold = s.results.iter().map(|r| r.buy_hold).sum::<f64>() / k;
    s.tick_chaser_return = chaser_eq / k;
    s.trades = all.len();
    let wins: f64 = all.iter().filter(|t| t.ret > 0.0).map(|t| t.ret).sum();
    let losses: f64 = -all
        .iter()
        .filter(|t| t.ret <= 0.0)
        .map(|t| t.ret)
        .sum::<f64>();
    s.win_rate = if all.is_empty() {
        0.0
    } else {
        all.iter().filter(|t| t.ret > 0.0).count() as f64 / all.len() as f64
    };
    s.profit_factor = if losses > 0.0 {
        wins / losses
    } else if wins > 0.0 {
        f64::INFINITY
    } else {
        0.0
    };
    // Drawdown on closed trades, each moving the whole budget by ret / k.
    all.sort_by_key(|t| t.exit_t);
    let (mut eq, mut peak, mut dd) = (1.0f64, 1.0f64, 0.0f64);
    for t in &all {
        eq *= 1.0 + t.ret / k;
        peak = peak.max(eq);
        dd = dd.max(1.0 - eq / peak);
    }
    s.max_drawdown = dd;
    // Robustness: the same rules with other breakout windows and stop widths (not used to pick).
    for lookback in [30usize, 60, 120] {
        for trail in [0.008, 0.015, 0.03] {
            let mut c = cfg.clone();
            c.lookback_minutes = lookback;
            c.trail_min = trail;
            c.trail_max = trail;
            let tot = data
                .iter()
                .map(|(sym, bars)| backtest_symbol(sym, bars, &c, cost_of(sym)).net_return)
                .sum::<f64>()
                / k;
            s.sensitivity.push((lookback, trail, tot));
        }
    }
    s.passes = s.total_return > 0.0
        && s.profit_factor >= cfg.min_profit_factor
        && s.trades >= cfg.min_backtest_trades;
    s.verdict = if s.passes {
        format!(
            "PASSED: {:+.2}% after costs over {:.0} days, profit factor {:.2}, {} trades. New trades allowed.",
            100.0 * s.total_return,
            s.days,
            s.profit_factor,
            s.trades
        )
    } else if s.trades < cfg.min_backtest_trades {
        format!(
            "NOT ENOUGH TRADES: {} test trades (need {}). New trades paused.",
            s.trades, cfg.min_backtest_trades
        )
    } else {
        format!(
            "FAILED: {:+.2}% after costs over {:.0} days, profit factor {:.2} (need > 0% and >= {:.2}). New trades paused until the test passes.",
            100.0 * s.total_return,
            s.days,
            s.profit_factor,
            cfg.min_profit_factor
        )
    };
    s.text = format_summary(&s, cfg, &cost_of);
    s
}

fn format_summary(
    s: &BacktestSummary,
    cfg: &MomentumConfig,
    cost_of: &dyn Fn(&str) -> f64,
) -> String {
    let mut t = String::new();
    let _ = writeln!(
        t,
        "Fast breakout strategy: history test ({:.1} days of minute prices)",
        s.days
    );
    let _ = writeln!(t, "{}\n", s.verdict);
    let _ = writeln!(
        t,
        "Rules: buy when a minute closes above its {}-min high in an uptrend; sell {:.1}-{:.1}% below the peak since buying; max hold {}h.",
        cfg.lookback_minutes,
        cfg.trail_min * 100.0,
        cfg.trail_max * 100.0,
        cfg.max_hold_hours
    );
    let _ = writeln!(
        t,
        "Costs per buy and per sell: fee {:.0} bps + slippage {:.0} bps + half the bid/ask gap.\n",
        cfg.fee_bps, cfg.slippage_bps
    );
    let _ = writeln!(
        t,
        "{:<10} {:>7} {:>7} {:>10} {:>10} {:>9}",
        "coin", "trades", "win %", "strategy", "just hold", "cost/side"
    );
    for r in &s.results {
        let wins = r.trades.iter().filter(|x| x.ret > 0.0).count();
        let _ = writeln!(
            t,
            "{:<10} {:>7} {:>6.0}% {:>+9.2}% {:>+9.2}% {:>8.2}%",
            r.symbol,
            r.trades.len(),
            if r.trades.is_empty() {
                0.0
            } else {
                100.0 * wins as f64 / r.trades.len() as f64
            },
            100.0 * r.net_return,
            100.0 * r.buy_hold,
            100.0 * cost_of(&r.symbol)
        );
    }
    let _ = writeln!(
        t,
        "{:<10} {:>7} {:>6.0}% {:>+9.2}% {:>+9.2}%   (equal slices)",
        "ALL",
        s.trades,
        100.0 * s.win_rate,
        100.0 * s.total_return,
        100.0 * s.buy_hold
    );
    let _ = writeln!(
        t,
        "\nProfit factor {:.2} (wins / losses) · worst drop {:.2}% · {:.1} trades a day",
        s.profit_factor,
        100.0 * s.max_drawdown,
        s.trades as f64 / s.days.max(1.0)
    );
    let _ = writeln!(
        t,
        "\nFor comparison, \"buy every small rise, sell every small dip\" (each minute): {} trades, {:+.2}% after costs.",
        s.tick_chaser_trades,
        100.0 * s.tick_chaser_return
    );
    let _ = writeln!(
        t,
        "\nSame rules, other settings (shows whether the result depends on lucky settings):"
    );
    let _ = writeln!(t, "  breakout window   stop 0.8%   stop 1.5%   stop 3.0%");
    for lookback in [30usize, 60, 120] {
        let row: Vec<String> = s
            .sensitivity
            .iter()
            .filter(|x| x.0 == lookback)
            .map(|x| format!("{:>+9.2}%", 100.0 * x.2))
            .collect();
        let _ = writeln!(t, "  {:>4} min      {}", lookback, row.join("  "));
    }
    t
}

// ---------------------------------------------------------------------------------------------
// Minute history (BtcTurk graph API, TradingView format) and its cache
// ---------------------------------------------------------------------------------------------

fn num(v: &serde_json::Value) -> Option<f64> {
    v.as_f64()
        .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
}

/// Parse `{"s":"ok","t":[..],"o":[..],"h":[..],"l":[..],"c":[..]}`. "no_data" gives no bars.
pub fn parse_klines(body: &str) -> anyhow::Result<Vec<Bar>> {
    let v: serde_json::Value = serde_json::from_str(body)?;
    let status = v.get("s").and_then(|s| s.as_str()).unwrap_or("");
    if status == "no_data" {
        return Ok(Vec::new());
    }
    anyhow::ensure!(status == "ok", "history status {status:?}");
    let arr = |k: &str| -> anyhow::Result<Vec<f64>> {
        v.get(k)
            .and_then(|a| a.as_array())
            .ok_or_else(|| anyhow::anyhow!("history: missing {k}"))?
            .iter()
            .map(|x| num(x).ok_or_else(|| anyhow::anyhow!("history: bad number in {k}")))
            .collect()
    };
    let (t, o, h, l, c) = (arr("t")?, arr("o")?, arr("h")?, arr("l")?, arr("c")?);
    anyhow::ensure!(
        [o.len(), h.len(), l.len(), c.len()]
            .iter()
            .all(|n| *n == t.len()),
        "history: arrays of different length"
    );
    let mut bars: Vec<Bar> = (0..t.len())
        .map(|i| Bar {
            // Timestamps in seconds (or milliseconds, normalised).
            t: {
                let x = t[i] as i64;
                let s = if x > 100_000_000_000 { x / 1000 } else { x };
                s - s.rem_euclid(60)
            },
            o: o[i],
            h: h[i],
            l: l[i],
            c: c[i],
        })
        .filter(|b| b.o > 0.0 && b.h > 0.0 && b.l > 0.0 && b.c > 0.0 && b.h >= b.l)
        .collect();
    bars.sort_by_key(|b| b.t);
    bars.dedup_by_key(|b| b.t);
    Ok(bars)
}

/// Download minute bars for `pair` between two times, in 12-hour pieces.
pub async fn download_minutes(
    http: &dyn HttpClient,
    url: &str,
    pair: &str,
    from: i64,
    to: i64,
) -> anyhow::Result<Vec<Bar>> {
    let headers = vec![("User-Agent".to_string(), "Mozilla/5.0".to_string())];
    let mut out: BTreeMap<i64, Bar> = BTreeMap::new();
    let mut a = from;
    while a < to {
        let b = (a + 12 * 3600).min(to);
        let u = format!("{url}?symbol={pair}&resolution=1&from={a}&to={b}");
        let resp = http.get(&u, &headers).await?;
        anyhow::ensure!(resp.status == 200, "HTTP {} for {pair}", resp.status);
        for bar in parse_klines(&resp.body)? {
            out.insert(bar.t, bar);
        }
        a = b;
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    }
    Ok(out.into_values().collect())
}

pub fn bars_to_csv(bars: &[Bar]) -> String {
    let mut s = String::from("t,o,h,l,c\n");
    for b in bars {
        let _ = writeln!(s, "{},{},{},{},{}", b.t, b.o, b.h, b.l, b.c);
    }
    s
}

pub fn bars_from_csv(text: &str) -> Vec<Bar> {
    text.lines()
        .skip(1)
        .filter_map(|l| {
            let f: Vec<&str> = l.split(',').collect();
            if f.len() != 5 {
                return None;
            }
            Some(Bar {
                t: f[0].parse().ok()?,
                o: f[1].parse().ok()?,
                h: f[2].parse().ok()?,
                l: f[3].parse().ok()?,
                c: f[4].parse().ok()?,
            })
        })
        .collect()
}

/// Bring a coin's cached minute history (`dir/<symbol>.csv`) up to date and return the last
/// `days` of it.
pub async fn refresh_history(
    http: &dyn HttpClient,
    cfg: &MomentumConfig,
    sym: &MomentumSymbol,
    dir: &std::path::Path,
    now: Timestamp,
) -> anyhow::Result<Vec<Bar>> {
    std::fs::create_dir_all(dir)?;
    let path = dir.join(format!("{}.csv", sym.symbol));
    let mut bars = std::fs::read_to_string(&path)
        .map(|t| bars_from_csv(&t))
        .unwrap_or_default();
    let now_s = now.timestamp();
    let start = now_s - cfg.backtest_days * 86_400;
    bars.retain(|b| b.t >= start);
    let from = bars.last().map_or(start, |b| b.t + 60);
    if now_s - from > 120 {
        let new = download_minutes(http, &cfg.history_url, &sym.pair, from, now_s).await?;
        let mut map: BTreeMap<i64, Bar> = bars.into_iter().map(|b| (b.t, b)).collect();
        for b in new {
            map.insert(b.t, b);
        }
        bars = map.into_values().collect();
    }
    // Only finished minutes.
    bars.retain(|b| b.t + 60 <= now_s);
    std::fs::write(&path, bars_to_csv(&bars))?;
    Ok(bars)
}

pub fn ts(t: i64) -> DateTime<Utc> {
    DateTime::from_timestamp(t, 0).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> MomentumConfig {
        MomentumConfig {
            enabled: true,
            lookback_minutes: 10,
            fast_minutes: 5,
            slow_minutes: 20,
            atr_minutes: 5,
            trail_min: 0.01,
            trail_max: 0.01,
            cooldown_minutes: 0,
            ..Default::default()
        }
    }

    fn series(prices: &[f64]) -> Vec<Bar> {
        prices
            .iter()
            .enumerate()
            .map(|(i, p)| Bar {
                t: 1_700_000_040 + 60 * i as i64,
                o: *p,
                h: *p,
                l: *p,
                c: *p,
            })
            .collect()
    }

    #[test]
    fn bars_are_built_per_minute() {
        let mut b = Bars::new(100);
        b.update(120, 10.0);
        b.update(150, 12.0);
        b.update(170, 9.0);
        b.update(185, 11.0);
        assert_eq!(b.bars.len(), 2);
        assert_eq!(
            b.bars[0],
            Bar {
                t: 120,
                o: 10.0,
                h: 12.0,
                l: 9.0,
                c: 9.0
            }
        );
        assert_eq!(b.finished(179).len(), 0);
        assert_eq!(b.finished(180).len(), 1);
    }

    #[test]
    fn a_breakout_in_an_uptrend_buys_and_a_flat_market_does_not() {
        let c = cfg();
        let flat = series(&[100.0; 40]);
        assert!(entry_signal(&flat, &c).is_none());
        let mut p: Vec<f64> = (0..40).map(|i| 100.0 + i as f64 * 0.1).collect();
        p.push(110.0);
        assert!(entry_signal(&series(&p), &c).is_some());
        // A spike in a downtrend is not bought.
        let mut d: Vec<f64> = (0..40).map(|i| 100.0 - i as f64 * 0.3).collect();
        d.push(91.2); // just above the 10-minute high, still below the falling long average
        assert!(entry_signal(&series(&d), &c).is_none());
    }

    #[test]
    fn a_steady_rise_profits_and_the_trailing_stop_sells_on_the_turn() {
        let c = cfg();
        let mut p: Vec<f64> = (0..30).map(|i| 100.0 + i as f64 * 0.05).collect();
        p.extend((1..=40).map(|i| 101.5 * (1.0 + 0.004 * i as f64)));
        p.extend((1..=10).map(|i| 117.0 * (1.0 - 0.005 * i as f64)));
        let r = backtest_symbol("X", &series(&p), &c, 0.003);
        assert_eq!(r.trades.len(), 1, "{:?}", r.trades);
        assert!(r.net_return > 0.05, "{}", r.net_return);
        assert!(
            r.trades[0].exit_t < series(&p).last().unwrap().t,
            "sold on the turn, not at the end"
        );
    }

    #[test]
    fn chasing_every_wiggle_loses_to_costs() {
        let wiggle: Vec<f64> = (0..2000)
            .map(|i| 100.0 + if i % 2 == 0 { 0.05 } else { -0.05 })
            .collect();
        let (trades, ret) = backtest_tick_chaser(&series(&wiggle), 0.0035);
        assert!(trades > 900);
        assert!(ret < -0.9, "{ret}");
    }

    #[test]
    fn klines_parse_from_the_tradingview_format() {
        let body = r#"{"s":"ok","t":[1700000040,1700000100],"o":["1.0",1.1],"h":[1.2,1.3],"l":[0.9,1.0],"c":[1.1,1.2],"v":[5,6]}"#;
        let b = parse_klines(body).unwrap();
        assert_eq!(b.len(), 2);
        assert_eq!(b[0].t % 60, 0);
        assert_eq!(b[0].o, 1.0);
        assert!(parse_klines(r#"{"s":"no_data"}"#).unwrap().is_empty());
        assert!(parse_klines(r#"{"s":"error"}"#).is_err());
        let csv = bars_to_csv(&b);
        assert_eq!(bars_from_csv(&csv), b);
    }
}

#[cfg(test)]
mod month_test {
    use super::*;

    /// A random walk (no real trend): costs should make the wiggle-chaser lose heavily; the
    /// test over a month of six coins must also be quick.
    #[test]
    fn a_month_of_six_random_coins_is_quick_and_the_wiggle_chaser_loses() {
        let mut seed: u64 = 42;
        let mut rnd = || {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            ((seed >> 33) as f64 / (1u64 << 31) as f64) - 0.5
        };
        let mut data = BTreeMap::new();
        for sym in ["A", "B", "C", "D", "E", "F"] {
            let mut p = 100.0;
            let bars: Vec<Bar> = (0..30 * 1440)
                .map(|i| {
                    let o = p;
                    p *= 1.0 + 0.002 * rnd();
                    Bar {
                        t: 60 * i as i64,
                        o,
                        h: o.max(p) * 1.0003,
                        l: o.min(p) * 0.9997,
                        c: p,
                    }
                })
                .collect();
            data.insert(sym.to_string(), bars);
        }
        let cfg = MomentumConfig {
            enabled: true,
            ..Default::default()
        };
        let started = std::time::Instant::now();
        let s = backtest(&data, &BTreeMap::new(), &cfg);
        assert!(
            started.elapsed().as_secs() < 60,
            "took {:?}",
            started.elapsed()
        );
        assert!(s.tick_chaser_trades > 50_000);
        assert!(s.tick_chaser_return < -0.99, "{}", s.tick_chaser_return);
        assert!(s.text.contains("history test"));
    }
}
