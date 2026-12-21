//! Continuous map learning.
//!
//! Every story the triage step reads moves some points on the map ("rates down", "oil up").
//! The map then predicts a direction for every asset it can reach. This module remembers those
//! predictions with the prices at the time, and once the horizon has passed it checks what
//! really happened:
//!
//! * each asset's move is measured **against its peers** (same asset class), so a market-wide
//!   rally or crash does not count as the story's effect;
//! * moves smaller than `min_move` are noise and teach nothing;
//! * every link on a path that predicted the right direction gains evidence, every link on a
//!   path that predicted the wrong one loses it (shared by how much each path contributed).
//!
//! Link strengths are then scaled by how often they held, slowly: recent evidence counts more
//! (half-life), little evidence changes almost nothing, the scale stays within
//! [`min_multiplier`, `max_multiplier`] (hand-made links never disappear) and moves at most
//! `max_step_per_day` per day, so one strange week cannot rewrite the map.
//!
//! New links: when a point on the map ("rates down") and an asset with no link between them
//! move together on enough separate days, far more often than chance, a new link is added
//! with a small weight. It is then checked like every other link.

use std::collections::BTreeMap;
use std::sync::Mutex;

use at_core::{AssetUniverse, Id, MarketData, Timestamp};
use chrono::{Duration, NaiveDate};
use serde::{Deserialize, Serialize};

use crate::graph::{Edge, ExposureGraph, Seed};

/// `[reasoning.learning]`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LearningConfig {
    /// Learn at all.
    pub enabled: bool,
    /// How long after a story the outcome is measured.
    pub horizon_hours: i64,
    /// Give up on a prediction whose prices did not update within this many hours.
    pub max_wait_hours: i64,
    /// Moves (beyond peers) smaller than this are noise.
    pub min_move: f64,
    /// Evidence half-life in days.
    pub half_life_days: f64,
    /// Evidence needed for half of the full change (more evidence, bigger change).
    pub evidence_scale: f64,
    /// Lowest and highest scale applied to a link's strength.
    pub min_multiplier: f64,
    pub max_multiplier: f64,
    /// Largest change of a link's scale per day.
    pub max_step_per_day: f64,
    /// Add new links when the evidence is strong.
    pub discover: bool,
    /// Separate days with a clear move needed before a new link is considered.
    pub discover_min_days: usize,
    /// Share of those days that must agree on the direction.
    pub discover_min_agreement: f64,
    /// Chance of seeing that agreement by luck must be below this.
    pub discover_max_p: f64,
    /// Weight of a new link at full agreement.
    pub discover_max_weight: f64,
}

impl Default for LearningConfig {
    fn default() -> Self {
        LearningConfig {
            enabled: true,
            horizon_hours: 24,
            max_wait_hours: 96,
            min_move: 0.005,
            half_life_days: 90.0,
            evidence_scale: 4.0,
            min_multiplier: 0.3,
            max_multiplier: 1.7,
            max_step_per_day: 0.1,
            discover: true,
            discover_min_days: 8,
            discover_min_agreement: 0.8,
            discover_max_p: 0.01,
            discover_max_weight: 0.35,
        }
    }
}

impl LearningConfig {
    pub fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.horizon_hours >= 1 && self.max_wait_hours >= self.horizon_hours,
            "learning: need 1 <= horizon_hours <= max_wait_hours"
        );
        anyhow::ensure!(
            self.min_move.is_finite() && (0.0..0.2).contains(&self.min_move),
            "learning.min_move must be in [0, 0.2)"
        );
        anyhow::ensure!(
            self.half_life_days > 0.0 && self.evidence_scale > 0.0,
            "learning: half_life_days and evidence_scale must be positive"
        );
        anyhow::ensure!(
            0.0 < self.min_multiplier
                && self.min_multiplier <= 1.0
                && (1.0..=3.0).contains(&self.max_multiplier),
            "learning: need 0 < min_multiplier <= 1 <= max_multiplier <= 3"
        );
        anyhow::ensure!(
            self.max_step_per_day > 0.0 && self.max_step_per_day <= 1.0,
            "learning.max_step_per_day must be in (0, 1]"
        );
        anyhow::ensure!(
            self.discover_min_days >= 3
                && (0.5..=1.0).contains(&self.discover_min_agreement)
                && self.discover_max_p > 0.0
                && self.discover_max_p < 0.5
                && self.discover_max_weight > 0.0
                && self.discover_max_weight <= 1.0,
            "learning: discover_* settings out of range"
        );
        Ok(())
    }
}

/// One story's predictions, waiting for the outcome.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Prediction {
    event_id: Id,
    title: String,
    at: Timestamp,
    /// Seed node and direction (+1 up, -1 down).
    seeds: Vec<(String, i8)>,
    /// Price and price time when the story was read, per symbol.
    refs: BTreeMap<String, (f64, Timestamp)>,
    /// Asset class per symbol (peer group).
    classes: BTreeMap<String, String>,
    /// Per asset: each path's signed contribution and the links it used.
    paths: BTreeMap<String, Vec<(f64, Vec<String>)>>,
    /// Raw returns measured so far.
    #[serde(default)]
    returns: BTreeMap<String, f64>,
}

/// Evidence for one link: (time, share of the credit, held).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct EdgeStats {
    obs: Vec<(Timestamp, f64, bool)>,
}

/// Co-movement of a map point and an asset: per day, the asset's move sign times the point's
/// direction (+1 = they moved the same way).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct PairStats {
    days: BTreeMap<NaiveDate, i8>,
}

/// Everything the learner keeps (saved to `map_learning.json`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct LearnerState {
    pending: Vec<Prediction>,
    edges: BTreeMap<String, EdgeStats>,
    pairs: BTreeMap<String, PairStats>,
    /// Scale currently applied per link.
    applied: BTreeMap<String, f64>,
    last_step_day: Option<NaiveDate>,
    stories_checked: u64,
    links_scored: u64,
}

const MAX_PENDING: usize = 3000;
const MAX_OBS_PER_EDGE: usize = 400;
const MAX_DAYS_PER_PAIR: usize = 500;

/// Thread-safe learner.
pub struct MapLearner {
    cfg: LearningConfig,
    st: Mutex<LearnerState>,
}

fn sign(x: f64) -> i8 {
    if x > 0.0 {
        1
    } else if x < 0.0 {
        -1
    } else {
        0
    }
}

/// Two-sided binomial test p-value for `k` of `n` agreeing under a fair coin.
pub fn binomial_p(k: usize, n: usize) -> f64 {
    if n == 0 {
        return 1.0;
    }
    let k = k.max(n - k);
    let mut tail = 0.0;
    // P(X >= k) with X ~ Bin(n, 0.5), via log-space binomial coefficients.
    let ln2n = n as f64 * std::f64::consts::LN_2;
    for i in k..=n {
        let lnc: f64 = (1..=i).map(|j| ((n - i + j) as f64 / j as f64).ln()).sum();
        tail += (lnc - ln2n).exp();
    }
    (2.0 * tail).min(1.0)
}

impl MapLearner {
    pub fn new(cfg: LearningConfig) -> Self {
        MapLearner {
            cfg,
            st: Mutex::new(LearnerState::default()),
        }
    }

    pub fn config(&self) -> &LearningConfig {
        &self.cfg
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, LearnerState> {
        self.st.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Replace the state (from `map_learning.json`).
    pub fn restore(&self, state: LearnerState) {
        *self.lock() = state;
    }

    pub fn snapshot(&self) -> LearnerState {
        self.lock().clone()
    }

    /// Number of stories waiting for their outcome.
    pub fn pending(&self) -> usize {
        self.lock().pending.len()
    }

    /// Remember what a story predicts for every asset the map reaches, with today's prices.
    #[allow(clippy::too_many_arguments)]
    pub fn record(
        &self,
        event_id: Id,
        title: &str,
        now: Timestamp,
        seeds: &[Seed],
        graph: &ExposureGraph,
        md: &dyn MarketData,
        universe: &AssetUniverse,
        max_depth: usize,
        decay: f64,
    ) {
        if !self.cfg.enabled || seeds.is_empty() {
            return;
        }
        let mut refs = BTreeMap::new();
        let mut classes = BTreeMap::new();
        for a in universe.iter().filter(|a| a.tradeable) {
            if let Some(q) = md.quote(&a.symbol) {
                let px = q.mid();
                if px.is_finite() && px > 0.0 {
                    refs.insert(a.symbol.clone(), (px, q.at));
                    classes.insert(a.symbol.clone(), format!("{:?}", a.class));
                }
            }
        }
        if refs.is_empty() {
            return;
        }
        let mut paths = graph.path_edges(seeds, max_depth, decay);
        paths.retain(|sym, _| refs.contains_key(sym));
        let seeds: Vec<(String, i8)> = seeds
            .iter()
            .map(|s| (s.node_id.clone(), s.direction.sign() as i8))
            .collect();
        let mut st = self.lock();
        // A story is learned from once (its first analysis).
        if st.pending.iter().any(|p| p.event_id == event_id) {
            return;
        }
        if st.pending.len() >= MAX_PENDING {
            st.pending.remove(0);
        }
        st.pending.push(Prediction {
            event_id,
            title: title.chars().take(120).collect(),
            at: now,
            seeds,
            refs,
            classes,
            paths,
            returns: BTreeMap::new(),
        });
    }

    /// Measure the outcome of stories whose horizon has passed. Returns how many stories were
    /// finished in this pass.
    pub fn resolve(&self, now: Timestamp, md: &dyn MarketData) -> usize {
        if !self.cfg.enabled {
            return 0;
        }
        let horizon = Duration::hours(self.cfg.horizon_hours);
        let max_wait = Duration::hours(self.cfg.max_wait_hours);
        let mut st = self.lock();
        let mut finished = Vec::new();
        let mut keep = Vec::new();
        for mut p in std::mem::take(&mut st.pending) {
            if now - p.at < horizon {
                keep.push(p);
                continue;
            }
            // Measure each asset once its price has moved on by at least half the horizon
            // (closed markets wait for their next price).
            for (sym, (px0, t0)) in &p.refs {
                if p.returns.contains_key(sym) {
                    continue;
                }
                if let Some(q) = md.quote(sym) {
                    let px1 = q.mid();
                    if q.at - *t0 >= horizon / 2 && px1.is_finite() && px1 > 0.0 {
                        p.returns.insert(sym.clone(), px1 / px0 - 1.0);
                    }
                }
            }
            if p.returns.len() == p.refs.len() || now - p.at >= max_wait {
                finished.push(p);
            } else {
                keep.push(p);
            }
        }
        st.pending = keep;
        let n = finished.len();
        for p in finished {
            self.learn_from(&mut st, &p);
        }
        n
    }

    fn learn_from(&self, st: &mut LearnerState, p: &Prediction) {
        if p.returns.is_empty() {
            return;
        }
        // Move beyond peers: subtract the average move of the other assets of the same class.
        let mut by_class: BTreeMap<&str, Vec<(&str, f64)>> = BTreeMap::new();
        for (sym, r) in &p.returns {
            let class = p.classes.get(sym).map(String::as_str).unwrap_or("");
            by_class.entry(class).or_default().push((sym.as_str(), *r));
        }
        let mut abnormal: BTreeMap<&str, f64> = BTreeMap::new();
        for members in by_class.values() {
            for (sym, r) in members {
                let others: Vec<f64> = members
                    .iter()
                    .filter(|(s, _)| s != sym)
                    .map(|(_, x)| *x)
                    .collect();
                let peer = if others.len() >= 2 {
                    others.iter().sum::<f64>() / others.len() as f64
                } else {
                    0.0
                };
                abnormal.insert(sym, r - peer);
            }
        }
        st.stories_checked += 1;
        let day = p.at.date_naive();
        for (sym, abn) in &abnormal {
            if abn.abs() < self.cfg.min_move {
                continue;
            }
            let moved = sign(*abn);
            // Links on the paths that reached this asset.
            if let Some(paths) = p.paths.get(*sym) {
                let total: f64 = paths.iter().map(|(c, _)| c.abs()).sum();
                if total > 0.0 {
                    for (c, edges) in paths {
                        let share = c.abs() / total;
                        let held = sign(*c) == moved;
                        for key in edges {
                            let e = st.edges.entry(key.clone()).or_default();
                            e.obs.push((p.at, share, held));
                            if e.obs.len() > MAX_OBS_PER_EDGE {
                                e.obs.remove(0);
                            }
                            st.links_scored += 1;
                        }
                    }
                }
            }
            // Co-movement of each seed point with this asset (for new links).
            if self.cfg.discover {
                for (node, dir) in &p.seeds {
                    let pair = st.pairs.entry(format!("{node}->{sym}")).or_default();
                    pair.days.insert(day, moved * dir);
                    while pair.days.len() > MAX_DAYS_PER_PAIR {
                        let first = *pair.days.keys().next().expect("non-empty");
                        pair.days.remove(&first);
                    }
                }
            }
        }
    }

    /// Weighted evidence for a link: (decayed weight, decayed held weight).
    fn evidence(&self, stats: &EdgeStats, now: Timestamp) -> (f64, f64) {
        let mut n = 0.0;
        let mut h = 0.0;
        for (t, share, held) in &stats.obs {
            let age_days = (now - *t).num_seconds().max(0) as f64 / 86_400.0;
            let w = share * 0.5f64.powf(age_days / self.cfg.half_life_days);
            n += w;
            if *held {
                h += w;
            }
        }
        (n, h)
    }

    /// The scale a link's evidence points to (before the daily speed limit).
    fn target_multiplier(&self, n: f64, h: f64) -> f64 {
        let rel = (1.0 + h) / (2.0 + n);
        let certainty = n / (n + self.cfg.evidence_scale);
        (1.0 + 2.0 * (rel - 0.5) * certainty)
            .clamp(self.cfg.min_multiplier, self.cfg.max_multiplier)
    }

    /// Once per day: move every link's applied scale toward what its evidence says, by at most
    /// `max_step_per_day` per day since the last step. Returns true if anything changed.
    pub fn step(&self, now: Timestamp) -> bool {
        if !self.cfg.enabled {
            return false;
        }
        let today = now.date_naive();
        let mut st = self.lock();
        let days = match st.last_step_day {
            Some(d) if d >= today => return false,
            Some(d) => (today - d).num_days().clamp(1, 7) as f64,
            None => 1.0,
        };
        let max_step = self.cfg.max_step_per_day * days;
        let targets: Vec<(String, f64)> = st
            .edges
            .iter()
            .map(|(k, s)| {
                let (n, h) = self.evidence(s, now);
                (k.clone(), self.target_multiplier(n, h))
            })
            .collect();
        let mut changed = false;
        for (k, target) in targets {
            let cur = st.applied.get(&k).copied().unwrap_or(1.0);
            let next = cur + (target - cur).clamp(-max_step, max_step);
            if (next - cur).abs() > 1e-9 {
                changed = true;
            }
            st.applied.insert(k, next);
        }
        st.last_step_day = Some(today);
        changed
    }

    /// Scales in force, keyed `"from->to"`.
    pub fn multipliers(&self) -> BTreeMap<String, f64> {
        self.lock().applied.clone()
    }

    /// New links with strong evidence that the map does not have yet.
    pub fn discovered(&self, graph: &ExposureGraph) -> Vec<Edge> {
        if !self.cfg.enabled || !self.cfg.discover {
            return Vec::new();
        }
        let st = self.lock();
        let mut out = Vec::new();
        for (key, pair) in &st.pairs {
            let n = pair.days.len();
            if n < self.cfg.discover_min_days {
                continue;
            }
            let same = pair.days.values().filter(|s| **s > 0).count();
            let k = same.max(n - same);
            let agreement = k as f64 / n as f64;
            if agreement < self.cfg.discover_min_agreement
                || binomial_p(k, n) > self.cfg.discover_max_p
            {
                continue;
            }
            let Some((node, sym)) = key.split_once("->") else {
                continue;
            };
            let Some(asset_node) = graph.asset_node(sym) else {
                continue;
            };
            if graph.edge(node, asset_node).is_some() {
                continue;
            }
            let weight = (self.cfg.discover_max_weight * (2.0 * agreement - 1.0)).clamp(0.01, 1.0);
            out.push(Edge {
                from: node.to_string(),
                to: asset_node.to_string(),
                sign: if same * 2 >= n { 1 } else { -1 },
                weight,
                note: format!("Learned: moved together on {k} of {n} days with news about {node}."),
            });
        }
        out
    }

    /// The map with everything learned applied.
    pub fn apply(&self, base: &ExposureGraph) -> ExposureGraph {
        let mults = self.multipliers();
        let learned_edges = self.discovered(base);
        base.with_learning(&mults, &learned_edges)
    }

    /// Plain-text report for the dashboard and `map-learning-report.txt`.
    pub fn report(&self, base: &ExposureGraph, now: Timestamp) -> String {
        use std::fmt::Write;
        let mut s = String::new();
        if !self.cfg.enabled {
            return "Map learning is off ([reasoning.learning] enabled = false).".into();
        }
        let new_links = self.discovered(base);
        let st = self.lock();
        let _ = writeln!(
            s,
            "Stories checked against prices: {} · waiting for their {}h outcome: {} · link checks: {}",
            st.stories_checked,
            self.cfg.horizon_hours,
            st.pending.len(),
            st.links_scored
        );
        let mut rows: Vec<(f64, &String, f64, f64)> = st
            .applied
            .iter()
            .map(|(k, m)| {
                let (n, h) = st
                    .edges
                    .get(k)
                    .map_or((0.0, 0.0), |e| self.evidence(e, now));
                (*m, k, n, h)
            })
            .filter(|(m, ..)| (m - 1.0).abs() >= 0.02)
            .collect();
        rows.sort_by(|a, b| b.0.total_cmp(&a.0));
        let fmt_row = |s: &mut String, (m, k, n, h): &(f64, &String, f64, f64)| {
            let base_w = k
                .split_once("->")
                .and_then(|(f, t)| base.edge(f, t))
                .map(|e| e.weight);
            let _ = writeln!(
                s,
                "  {k:<58} x{m:.2}{}  (held {:.0}% of {:.1} weighted checks)",
                base_w.map_or(String::new(), |w| format!(
                    "  {w:.2} -> {:.2}",
                    (w * m).clamp(0.01, 1.0)
                )),
                100.0 * h / n.max(1e-9),
                n
            );
        };
        let stronger: Vec<_> = rows.iter().filter(|r| r.0 > 1.0).take(15).collect();
        let weaker: Vec<_> = rows.iter().rev().filter(|r| r.0 < 1.0).take(15).collect();
        let _ = writeln!(s, "\nStrengthened links (news on the left kept moving the right asset the predicted way):");
        if stronger.is_empty() {
            let _ = writeln!(s, "  none yet");
        }
        for r in stronger {
            fmt_row(&mut s, r);
        }
        let _ = writeln!(
            s,
            "\nWeakened links (the predicted move kept not happening):"
        );
        if weaker.is_empty() {
            let _ = writeln!(s, "  none yet");
        }
        for r in weaker {
            fmt_row(&mut s, r);
        }
        let _ = writeln!(s, "\nNew links found in the data:");
        if new_links.is_empty() {
            let _ = writeln!(
                s,
                "  none yet (needs {}+ separate days, {:.0}%+ agreement)",
                self.cfg.discover_min_days,
                self.cfg.discover_min_agreement * 100.0
            );
        }
        for e in &new_links {
            let _ = writeln!(
                s,
                "  {} -> {}  {}{:.2}  {}",
                e.from,
                e.to,
                if e.sign > 0 { "+" } else { "-" },
                e.weight,
                e.note
            );
        }
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn binomial_p_matches_known_values() {
        assert!((binomial_p(5, 10) - 1.0).abs() < 1e-9);
        // 10 of 10 heads: 2 * 1/1024
        assert!((binomial_p(10, 10) - 2.0 / 1024.0).abs() < 1e-12);
        assert!(binomial_p(9, 10) < 0.03);
        assert!(binomial_p(1, 10) < 0.03, "symmetric");
    }

    #[test]
    fn little_evidence_changes_little_and_scale_stays_in_bounds() {
        let l = MapLearner::new(LearningConfig::default());
        let one = l.target_multiplier(1.0, 1.0);
        assert!(
            one > 1.0 && one < 1.15,
            "one good check moves little: {one}"
        );
        let many = l.target_multiplier(40.0, 40.0);
        assert!(many > 1.5 && many <= 1.7, "{many}");
        let bad = l.target_multiplier(40.0, 0.0);
        assert!((bad - 0.3).abs() < 1e-9, "floor: {bad}");
    }
}
