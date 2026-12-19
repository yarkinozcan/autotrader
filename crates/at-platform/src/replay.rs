//! Deterministic replay: drive the pipeline with a [`SimClock`] and summarise what happened.
//!
//! The pipeline must have been built with the same `Arc<SimClock>` (as its `Arc<dyn Clock>`) that
//! is passed to [`Pipeline::run_replay`]; this is checked. Feeds/sources are expected to be
//! replay adapters that release data up to `clock.now()`.

use std::collections::BTreeMap;
use std::sync::Arc;

use anyhow::Context;
use chrono::Duration;
use serde::Serialize;

use at_core::{Alert, PipelineMessage, PortfolioSnapshot, SimClock, Timestamp, Verdict};

use crate::pipeline::{Pipeline, TickStats};

/// Safety valve against absurd `(to - from) / step` combinations.
pub const MAX_REPLAY_TICKS: i64 = 10_000_000;

/// Outcome of a replay run. Identical runs compare equal (alerts carry freshly minted ids, so compare those by content).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ReplayReport {
    /// First tick time.
    pub from: Timestamp,
    /// Last allowed tick time.
    pub to: Timestamp,
    /// Ticks executed.
    pub ticks: u64,
    /// Journal entries written during the replay, by message kind.
    pub messages: BTreeMap<String, u64>,
    /// Risk decisions approved.
    pub approved: u64,
    /// Risk decisions approved with modifications.
    pub modified: u64,
    /// Risk decisions rejected.
    pub rejected: u64,
    /// Fills.
    pub fills: u64,
    /// Equity before the first tick.
    pub start_equity: f64,
    /// Equity after the last tick.
    pub end_equity: f64,
    /// `end_equity / start_equity - 1` (0 if the start equity is not positive).
    pub total_return: f64,
    /// Largest peak-to-trough fall of equity as a positive fraction, sampled once per tick.
    pub max_drawdown: f64,
    /// Per-symbol PnL in base currency: change in position value plus net trade cash flow, fees
    /// included. FX factors are inferred from snapshots (1.0 for symbols never held in one).
    pub pnl_by_symbol: BTreeMap<String, f64>,
    /// Alerts raised (journaled) during the replay.
    pub alerts: Vec<Alert>,
    /// Sum of the per-tick counters.
    pub totals: TickStats,
}

/// `market_value / (quantity * market_price)` per symbol, i.e. the asset-currency -> base factor.
fn fx_factors(snap: &PortfolioSnapshot, into: &mut BTreeMap<String, f64>) {
    for p in &snap.positions {
        let denom = p.quantity * p.market_price;
        if denom.is_finite() && denom != 0.0 && p.market_value.is_finite() {
            let f = p.market_value / denom;
            if f.is_finite() && f > 0.0 {
                into.insert(p.symbol.clone(), f);
            }
        }
    }
}

fn position_values(snap: &PortfolioSnapshot) -> BTreeMap<String, f64> {
    snap.positions
        .iter()
        .map(|p| (p.symbol.clone(), p.market_value))
        .collect()
}

impl Pipeline {
    /// Advance `clock` from `from` to `to` in `step` increments, calling [`Pipeline::tick`] at
    /// each instant (inclusive of both ends when aligned), and summarise the run.
    pub async fn run_replay(
        &self,
        clock: Arc<SimClock>,
        from: Timestamp,
        to: Timestamp,
        step: Duration,
    ) -> anyhow::Result<ReplayReport> {
        anyhow::ensure!(
            std::ptr::eq(
                Arc::as_ptr(&clock) as *const (),
                Arc::as_ptr(&self.clock) as *const ()
            ),
            "run_replay: the SimClock must be the pipeline's own clock"
        );
        anyhow::ensure!(step > Duration::zero(), "run_replay: step must be positive");
        anyhow::ensure!(from <= to, "run_replay: from must not be after to");
        let planned = (to - from).num_milliseconds() / step.num_milliseconds().max(1);
        anyhow::ensure!(
            planned <= MAX_REPLAY_TICKS,
            "run_replay: {planned} ticks exceeds the limit of {MAX_REPLAY_TICKS}"
        );

        clock.set(from);
        let start_seq = self.journal.head()?.map(|(s, _)| s).unwrap_or(0);
        let start_snap = self.executor.snapshot().await;
        let start_values = position_values(&start_snap);
        let mut fx = BTreeMap::new();
        fx_factors(&start_snap, &mut fx);

        let mut totals = TickStats::default();
        let mut ticks = 0u64;
        let mut peak = start_snap.equity;
        let mut max_dd = 0.0f64;
        let mut end_snap = start_snap.clone();
        let mut t = from;
        while t <= to {
            clock.set(t);
            let stats = self.tick().await;
            totals.merge(&stats);
            ticks += 1;
            if let Some(snap) = self.latest_snapshot() {
                fx_factors(&snap, &mut fx);
                peak = peak.max(snap.equity);
                if peak > 0.0 {
                    max_dd = max_dd.max((peak - snap.equity) / peak);
                }
                end_snap = snap;
            }
            t = t.checked_add_signed(step).context("replay time overflow")?;
        }

        // Tally the journal entries written by this run.
        let mut messages: BTreeMap<String, u64> = BTreeMap::new();
        let (mut approved, mut modified, mut rejected, mut fills) = (0, 0, 0, 0);
        let mut cash_flow: BTreeMap<String, f64> = BTreeMap::new();
        let mut alerts = Vec::new();
        let mut from_seq = start_seq + 1;
        loop {
            let batch = self.journal.range(None, from_seq, i64::MAX, 2_000)?;
            let Some(last) = batch.last().map(|e| e.seq) else {
                break;
            };
            for entry in &batch {
                *messages.entry(entry.kind.clone()).or_default() += 1;
                match entry.message()? {
                    PipelineMessage::RiskDecision(d) => match d.verdict {
                        Verdict::Approved => approved += 1,
                        Verdict::Modified => modified += 1,
                        Verdict::Rejected => rejected += 1,
                    },
                    PipelineMessage::Fill(f) => {
                        fills += 1;
                        let factor = fx.get(&f.symbol).copied().unwrap_or(1.0);
                        *cash_flow.entry(f.symbol.clone()).or_default() +=
                            -f.side.sign() * f.quantity * f.price * factor - f.fee;
                    }
                    PipelineMessage::Alert(a) => alerts.push(a),
                    _ => {}
                }
            }
            from_seq = last + 1;
        }

        let end_values = position_values(&end_snap);
        let mut pnl_by_symbol = BTreeMap::new();
        let symbols: std::collections::BTreeSet<&String> = start_values
            .keys()
            .chain(end_values.keys())
            .chain(cash_flow.keys())
            .collect();
        for s in symbols {
            let pnl = end_values.get(s).copied().unwrap_or(0.0)
                - start_values.get(s).copied().unwrap_or(0.0)
                + cash_flow.get(s).copied().unwrap_or(0.0);
            pnl_by_symbol.insert(s.clone(), pnl);
        }

        let total_return = if start_snap.equity > 0.0 {
            end_snap.equity / start_snap.equity - 1.0
        } else {
            0.0
        };
        Ok(ReplayReport {
            from,
            to,
            ticks,
            messages,
            approved,
            modified,
            rejected,
            fills,
            start_equity: start_snap.equity,
            end_equity: end_snap.equity,
            total_return,
            max_drawdown: max_dd,
            pnl_by_symbol,
            alerts,
            totals,
        })
    }
}
