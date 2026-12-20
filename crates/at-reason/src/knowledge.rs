//! Learning from history: daily price series, past market episodes and patterns.
//!
//! Three layers:
//! 1. **Patterns as rules on the map.** A pattern ("a surprise rate cut weakens the lira") can add
//!    edges to the exposure graph. Their weight is not trusted blindly: it is set by layer 3.
//! 2. **Episode memory.** Past episodes (an election, a governor's dismissal, a rate U-turn) with
//!    what actually happened to each asset afterwards. When a new story moves the same map points,
//!    the closest episodes and their real outcomes are shown to the AI.
//! 3. **Checking patterns against the data.** Each pattern is tested on its episodes. A rule that
//!    held most of the time (recent episodes count more) keeps its weight; one that stopped
//!    working fades out.
//!
//! Moves are measured **beyond normal drift**: the lira has weakened most months for years, so
//! "USD/TRY rose after X" proves nothing. An episode's abnormal move is its return minus the
//! median return of windows of the same length over the year before it.

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::Context;
use chrono::{Datelike, NaiveDate};
use serde::{Deserialize, Serialize};

use crate::graph::{Edge, Move, Seed};

// ============================================================================ price history

/// Daily closes of one instrument, ascending by date.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct DailySeries {
    pub points: Vec<(NaiveDate, f64)>,
}

impl DailySeries {
    pub fn new(mut points: Vec<(NaiveDate, f64)>) -> Self {
        points.retain(|(_, v)| v.is_finite() && *v > 0.0);
        points.sort_by_key(|(d, _)| *d);
        points.dedup_by_key(|(d, _)| *d);
        DailySeries { points }
    }

    pub fn is_empty(&self) -> bool {
        self.points.is_empty()
    }

    pub fn last_date(&self) -> Option<NaiveDate> {
        self.points.last().map(|(d, _)| *d)
    }

    /// Last close strictly before `day`.
    fn before(&self, day: NaiveDate) -> Option<(NaiveDate, f64)> {
        let i = self.points.partition_point(|(d, _)| *d < day);
        i.checked_sub(1).map(|i| self.points[i])
    }

    /// Last close on or before `day`.
    fn on_or_before(&self, day: NaiveDate) -> Option<(NaiveDate, f64)> {
        let i = self.points.partition_point(|(d, _)| *d <= day);
        i.checked_sub(1).map(|i| self.points[i])
    }

    /// Return from the last close before `start` to the last close on or before
    /// `start + days`. `None` if either end is missing or the window is not over yet.
    pub fn ret(&self, start: NaiveDate, days: i64) -> Option<f64> {
        let (d0, p0) = self.before(start)?;
        let end = start + chrono::Duration::days(days);
        if self.last_date()? < end {
            return None; // window not complete
        }
        let (d1, p1) = self.on_or_before(end)?;
        // The base must be recent (no long data gap before the episode).
        if (start - d0).num_days() > 10 || d1 <= d0 {
            return None;
        }
        Some(p1 / p0 - 1.0)
    }

    /// Typical `days`-long return over the year before `start` (median of daily-stepped windows).
    pub fn baseline(&self, start: NaiveDate, days: i64) -> Option<f64> {
        let from = start - chrono::Duration::days(365);
        let mut rets = Vec::new();
        let mut d = from;
        while d + chrono::Duration::days(days) < start {
            if let Some(r) = self.ret_unchecked(d, days) {
                rets.push(r);
            }
            d += chrono::Duration::days(1);
        }
        if rets.len() < 60 {
            return None;
        }
        rets.sort_by(f64::total_cmp);
        Some(rets[rets.len() / 2])
    }

    fn ret_unchecked(&self, start: NaiveDate, days: i64) -> Option<f64> {
        let (_, p0) = self.on_or_before(start)?;
        let (_, p1) = self.on_or_before(start + chrono::Duration::days(days))?;
        Some(p1 / p0 - 1.0)
    }

    /// Move beyond normal drift: `ret - baseline`.
    pub fn abnormal(&self, start: NaiveDate, days: i64) -> Option<f64> {
        Some(self.ret(start, days)? - self.baseline(start, days)?)
    }

    /// `a x b x scale`, on dates both have (e.g. gold in USD x USD/TRY = gold in TRY).
    pub fn product(a: &DailySeries, b: &DailySeries, scale: f64) -> DailySeries {
        let bmap: BTreeMap<NaiveDate, f64> = b.points.iter().copied().collect();
        DailySeries::new(
            a.points
                .iter()
                .filter_map(|(d, v)| bmap.get(d).map(|w| (*d, v * w * scale)))
                .collect(),
        )
    }

    /// CSV `date,close` (one header line).
    pub fn to_csv(&self) -> String {
        let mut s = String::from("date,close\n");
        for (d, v) in &self.points {
            s.push_str(&format!("{d},{v}\n"));
        }
        s
    }

    pub fn from_csv(text: &str) -> anyhow::Result<Self> {
        let mut pts = Vec::new();
        for (i, line) in text.lines().enumerate().skip(1) {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let (d, v) = line
                .split_once(',')
                .with_context(|| format!("line {}: expected date,close", i + 1))?;
            pts.push((
                NaiveDate::parse_from_str(d.trim(), "%Y-%m-%d")
                    .with_context(|| format!("line {}", i + 1))?,
                v.trim()
                    .parse::<f64>()
                    .with_context(|| format!("line {}", i + 1))?,
            ));
        }
        Ok(DailySeries::new(pts))
    }
}

/// All series, by name (universe symbols where possible, e.g. "USDTRY", "AKBNK").
#[derive(Debug, Clone, Default)]
pub struct HistoryStore {
    pub series: BTreeMap<String, DailySeries>,
}

impl HistoryStore {
    /// Read every `<name>.csv` in `dir`. A missing folder is an empty store.
    pub fn load_dir(dir: &Path) -> anyhow::Result<Self> {
        let mut series = BTreeMap::new();
        if !dir.is_dir() {
            return Ok(HistoryStore { series });
        }
        for entry in std::fs::read_dir(dir)?.flatten() {
            let p = entry.path();
            if p.extension().is_some_and(|x| x == "csv") {
                let name = p
                    .file_stem()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let text = std::fs::read_to_string(&p)?;
                let s = DailySeries::from_csv(&text)
                    .with_context(|| format!("reading {}", p.display()))?;
                if !s.is_empty() {
                    series.insert(name, s);
                }
            }
        }
        Ok(HistoryStore { series })
    }

    pub fn get(&self, name: &str) -> Option<&DailySeries> {
        self.series.get(name)
    }
}

// ============================================================================ episodes & patterns

/// A map point an episode moved, for matching new stories to it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EpisodeSeed {
    pub node: String,
    pub direction: Move,
}

/// A past market episode.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Episode {
    pub id: String,
    /// Day the news broke (for a decision announced after the close, the next trading day).
    pub date: NaiveDate,
    pub title: String,
    #[serde(default)]
    pub tags: Vec<String>,
    /// Map points it moved.
    #[serde(default)]
    pub seeds: Vec<EpisodeSeed>,
    /// Where the facts were checked.
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub note: String,
}

/// A move a pattern predicts.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Expectation {
    /// History series name (e.g. "USDTRY").
    pub symbol: String,
    /// `up` or `down`, beyond normal drift.
    pub direction: Move,
    pub horizon_days: i64,
}

/// A pattern: the rule it adds to the map, and how to test it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Pattern {
    pub id: String,
    pub title: String,
    #[serde(default)]
    pub description: String,
    /// Tested on episodes carrying any of these tags.
    pub tags_any: Vec<String>,
    pub expect: Vec<Expectation>,
    /// Smallest abnormal move that counts as the market agreeing (fraction).
    #[serde(default = "default_min_move")]
    pub min_move: f64,
    /// Edges this pattern adds to the map; their weights are scaled by the evidence.
    #[serde(default)]
    pub edges: Vec<Edge>,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

fn default_min_move() -> f64 {
    0.01
}
fn default_true() -> bool {
    true
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct EpisodesFile {
    #[serde(default)]
    episodes: Vec<Episode>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct PatternsFile {
    #[serde(default)]
    patterns: Vec<Pattern>,
}

pub fn parse_episodes(src: &str) -> anyhow::Result<Vec<Episode>> {
    let f: EpisodesFile = toml::from_str(src).context("episodes file")?;
    let mut ids = std::collections::BTreeSet::new();
    for e in &f.episodes {
        anyhow::ensure!(ids.insert(e.id.clone()), "duplicate episode id {}", e.id);
    }
    Ok(f.episodes)
}

pub fn parse_patterns(src: &str) -> anyhow::Result<Vec<Pattern>> {
    let f: PatternsFile = toml::from_str(src).context("patterns file")?;
    let mut ids = std::collections::BTreeSet::new();
    for p in &f.patterns {
        anyhow::ensure!(ids.insert(p.id.clone()), "duplicate pattern id {}", p.id);
        anyhow::ensure!(
            !p.tags_any.is_empty() && !p.expect.is_empty(),
            "pattern {}: needs tags_any and expect",
            p.id
        );
        anyhow::ensure!(
            p.min_move > 0.0 && p.min_move < 1.0,
            "pattern {}: min_move in (0, 1)",
            p.id
        );
        for x in &p.expect {
            anyhow::ensure!(
                (1..=365).contains(&x.horizon_days),
                "pattern {}: horizon_days in 1..=365",
                p.id
            );
        }
    }
    Ok(f.patterns)
}

/// One test of a pattern on one episode.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PatternTest {
    pub episode: String,
    pub date: NaiveDate,
    pub symbol: String,
    pub horizon_days: i64,
    /// Abnormal move (beyond drift).
    pub abnormal: f64,
    pub held: bool,
}

/// How well a pattern held.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PatternReport {
    pub id: String,
    pub title: String,
    pub tests: Vec<PatternTest>,
    pub held: usize,
    /// Recency-weighted share of tests that held, with a neutral prior (2 tests at 50%).
    pub reliability: f64,
    /// Multiplier for the pattern's edges: 0 at 50% reliability (a coin flip), 1 at 85%+.
    pub weight_scale: f64,
}

/// Recent episodes count more: weight halves every this many years.
const HALF_LIFE_YEARS: f64 = 4.0;

pub fn evaluate_pattern(
    p: &Pattern,
    episodes: &[Episode],
    history: &HistoryStore,
    today: NaiveDate,
) -> PatternReport {
    let mut tests = Vec::new();
    let (mut w_held, mut w_all) = (0.0, 0.0);
    for ep in episodes
        .iter()
        .filter(|e| e.tags.iter().any(|t| p.tags_any.contains(t)))
    {
        let age_years = (today - ep.date).num_days().max(0) as f64 / 365.25;
        let w = 0.5f64.powf(age_years / HALF_LIFE_YEARS);
        for x in &p.expect {
            let Some(series) = history.get(&x.symbol) else {
                continue;
            };
            let Some(ab) = series.abnormal(ep.date, x.horizon_days) else {
                continue;
            };
            let held = ab * x.direction.sign() >= p.min_move;
            w_all += w;
            if held {
                w_held += w;
            }
            tests.push(PatternTest {
                episode: ep.id.clone(),
                date: ep.date,
                symbol: x.symbol.clone(),
                horizon_days: x.horizon_days,
                abnormal: ab,
                held,
            });
        }
    }
    let reliability = (1.0 + w_held) / (2.0 + w_all);
    PatternReport {
        id: p.id.clone(),
        title: p.title.clone(),
        held: tests.iter().filter(|t| t.held).count(),
        tests,
        reliability,
        weight_scale: ((reliability - 0.5) / 0.35).clamp(0.0, 1.0),
    }
}

/// The edges every enabled pattern adds to the map, with weights scaled by its evidence.
/// Edges of patterns that do not beat a coin flip are left out.
pub fn pattern_edges(patterns: &[Pattern], reports: &[PatternReport]) -> Vec<Edge> {
    let mut out = Vec::new();
    for p in patterns.iter().filter(|p| p.enabled) {
        let Some(r) = reports.iter().find(|r| r.id == p.id) else {
            continue;
        };
        if r.weight_scale <= 0.0 {
            continue;
        }
        for e in &p.edges {
            let mut e = e.clone();
            e.weight = (e.weight * r.weight_scale).clamp(0.01, 1.0);
            e.note = format!(
                "Pattern '{}' (held {}/{} times, reliability {:.0}%): {}",
                p.title,
                r.held,
                r.tests.len(),
                r.reliability * 100.0,
                e.note
            );
            out.push(e);
        }
    }
    out
}

// ============================================================================ episode memory

/// What happened to one series after an episode.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Outcome {
    pub symbol: String,
    /// Abnormal moves after 7 and 30 days (beyond drift), if known.
    pub abnormal_7d: Option<f64>,
    pub abnormal_30d: Option<f64>,
}

/// An episode with its measured outcomes.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct EpisodeOutcome {
    pub episode: Episode,
    pub outcomes: BTreeMap<String, Outcome>,
}

/// Episodes, their outcomes, and the pattern reports, ready for the reasoner.
#[derive(Debug, Clone, Default)]
pub struct EpisodeMemory {
    pub episodes: Vec<EpisodeOutcome>,
    pub patterns: Vec<PatternReport>,
    /// Pattern id -> tags it is tested on.
    pub pattern_tags: BTreeMap<String, Vec<String>>,
}

impl EpisodeMemory {
    pub fn build(
        episodes: &[Episode],
        patterns: &[Pattern],
        history: &HistoryStore,
        today: NaiveDate,
    ) -> Self {
        let mut out = Vec::new();
        for ep in episodes {
            let mut outcomes = BTreeMap::new();
            for (name, s) in &history.series {
                let a7 = s.abnormal(ep.date, 7);
                let a30 = s.abnormal(ep.date, 30);
                if a7.is_some() || a30.is_some() {
                    outcomes.insert(
                        name.clone(),
                        Outcome {
                            symbol: name.clone(),
                            abnormal_7d: a7,
                            abnormal_30d: a30,
                        },
                    );
                }
            }
            out.push(EpisodeOutcome {
                episode: ep.clone(),
                outcomes,
            });
        }
        let reports = patterns
            .iter()
            .filter(|p| p.enabled)
            .map(|p| evaluate_pattern(p, episodes, history, today))
            .collect();
        EpisodeMemory {
            episodes: out,
            patterns: reports,
            pattern_tags: patterns
                .iter()
                .map(|p| (p.id.clone(), p.tags_any.clone()))
                .collect(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.episodes.is_empty()
    }

    /// The `k` past episodes that moved the same map points the same way as `seeds` (most
    /// overlap first, then most recent). Episodes sharing nothing are never returned.
    pub fn similar(&self, seeds: &[Seed], k: usize) -> Vec<&EpisodeOutcome> {
        let mut scored: Vec<(f64, &EpisodeOutcome)> = self
            .episodes
            .iter()
            .filter_map(|e| {
                let score: f64 = e
                    .episode
                    .seeds
                    .iter()
                    .filter_map(|es| {
                        seeds
                            .iter()
                            .find(|s| s.node_id == es.node && s.direction == es.direction)
                            .map(|s| s.strength)
                    })
                    .sum();
                (score > 0.0).then_some((score, e))
            })
            .collect();
        scored.sort_by(|a, b| {
            b.0.total_cmp(&a.0)
                .then_with(|| b.1.episode.date.cmp(&a.1.episode.date))
        });
        scored.into_iter().take(k).map(|(_, e)| e).collect()
    }

    /// Prompt block: similar episodes with the outcomes for `symbols`, and how the related
    /// patterns held. Empty when nothing matches.
    pub fn prompt_block(&self, seeds: &[Seed], symbols: &[String], k: usize) -> String {
        let similar = self.similar(seeds, k);
        if similar.is_empty() {
            return String::new();
        }
        let pct = |v: Option<f64>| v.map_or("n/a".to_string(), |x| format!("{:+.1}%", x * 100.0));
        let mut s = String::from(
            "<past_episodes>\nSimilar past episodes from our own price history. Moves are beyond each asset's \
             normal drift at the time (abnormal returns after 7 and 30 days). Past outcomes are evidence, not \
             a forecast: regimes change.\n",
        );
        let mut tags: Vec<&String> = Vec::new();
        for e in &similar {
            s.push_str(&format!("- {} {}", e.episode.date, e.episode.title));
            let moves: Vec<String> = symbols
                .iter()
                .chain(std::iter::once(&"USDTRY".to_string()))
                .filter_map(|sym| e.outcomes.get(sym))
                .map(|o| {
                    format!(
                        "{} {} (7d) / {} (30d)",
                        o.symbol,
                        pct(o.abnormal_7d),
                        pct(o.abnormal_30d)
                    )
                })
                .collect::<std::collections::BTreeSet<_>>()
                .into_iter()
                .collect();
            if moves.is_empty() {
                s.push_str(": no price data for these assets\n");
            } else {
                s.push_str(&format!(": {}\n", moves.join("; ")));
            }
            tags.extend(e.episode.tags.iter());
        }
        let related: Vec<&PatternReport> = self
            .patterns
            .iter()
            .filter(|r| {
                self.pattern_tags
                    .get(&r.id)
                    .is_some_and(|t| t.iter().any(|x| tags.contains(&x)))
            })
            .collect();
        if !related.is_empty() {
            s.push_str("Related patterns, checked against history:\n");
            for r in related {
                s.push_str(&format!(
                    "- {}: held {}/{} times (reliability {:.0}%)\n",
                    r.title,
                    r.held,
                    r.tests.len(),
                    r.reliability * 100.0
                ));
            }
        }
        s.push_str("</past_episodes>\n");
        s
    }
}

/// Days since the Unix epoch (for tests and logs).
pub fn day(y: i32, m: u32, d: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(y, m, d).expect("valid date")
}

/// Weekdays between two dates (inclusive), for building synthetic test series.
pub fn weekdays(from: NaiveDate, to: NaiveDate) -> Vec<NaiveDate> {
    let mut d = from;
    let mut out = Vec::new();
    while d <= to {
        if d.weekday().number_from_monday() <= 5 {
            out.push(d);
        }
        d += chrono::Duration::days(1);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A series drifting up `drift` per weekday, with an extra `jump` from `jump_at` on.
    fn series(drift: f64, jump_at: Option<NaiveDate>, jump: f64) -> DailySeries {
        let mut v = 10.0;
        let mut pts = Vec::new();
        for d in weekdays(day(2020, 1, 1), day(2024, 12, 31)) {
            v *= 1.0 + drift;
            let bump = if jump_at.is_some_and(|j| d >= j) {
                1.0 + jump
            } else {
                1.0
            };
            pts.push((d, v * bump));
        }
        DailySeries::new(pts)
    }

    #[test]
    fn normal_drift_is_not_an_abnormal_move() {
        // A currency weakening 0.1% every day: +3% a month is "normal", not news.
        let s = series(0.001, None, 0.0);
        let raw = s.ret(day(2022, 6, 1), 30).unwrap();
        assert!(raw > 0.02, "{raw}");
        assert!(s.abnormal(day(2022, 6, 1), 30).unwrap().abs() < 0.005);
    }

    #[test]
    fn a_jump_shows_as_abnormal() {
        let s = series(0.001, Some(day(2022, 6, 2)), 0.10);
        let ab = s.abnormal(day(2022, 6, 1), 7).unwrap();
        assert!((ab - 0.10).abs() < 0.01, "{ab}");
        // Windows that are not over yet are not measured.
        assert!(s.abnormal(day(2024, 12, 28), 30).is_none());
    }

    #[test]
    fn csv_round_trip_and_products() {
        let s = series(0.0005, None, 0.0);
        let again = DailySeries::from_csv(&s.to_csv()).unwrap();
        assert_eq!(s.points.len(), again.points.len());
        let gold_try = DailySeries::product(&s, &s, 0.5);
        let (d, v) = s.points[10];
        assert!((gold_try.points.iter().find(|p| p.0 == d).unwrap().1 - v * v * 0.5).abs() < 1e-9);
    }

    fn ep(id: &str, date: NaiveDate, tag: &str, node: &str, dir: Move) -> Episode {
        Episode {
            id: id.into(),
            date,
            title: format!("episode {id}"),
            tags: vec![tag.into()],
            seeds: vec![EpisodeSeed {
                node: node.into(),
                direction: dir,
            }],
            source: String::new(),
            note: String::new(),
        }
    }

    fn cut_pattern() -> Pattern {
        Pattern {
            id: "cut_weakens_lira".into(),
            title: "Surprise cut weakens the lira".into(),
            description: String::new(),
            tags_any: vec!["rate_cut".into()],
            expect: vec![Expectation {
                symbol: "USDTRY".into(),
                direction: Move::Up,
                horizon_days: 30,
            }],
            min_move: 0.02,
            edges: vec![Edge {
                from: "election".into(),
                to: "policy_rate_tr".into(),
                sign: -1,
                weight: 0.5,
                note: "test".into(),
            }],
            enabled: true,
        }
    }

    #[test]
    fn a_pattern_that_held_keeps_weight_and_one_that_failed_fades() {
        // Three cuts, each followed by a 10% abnormal lira fall.
        let dates = [day(2021, 3, 1), day(2022, 3, 1), day(2023, 3, 1)];
        let mut v = 10.0;
        let mut pts = Vec::new();
        for d in weekdays(day(2020, 1, 1), day(2024, 12, 31)) {
            v *= 1.001;
            let jumps = dates.iter().filter(|j| d > **j).count() as i32;
            pts.push((d, v * 1.10f64.powi(jumps)));
        }
        let mut h = HistoryStore::default();
        h.series.insert("USDTRY".into(), DailySeries::new(pts));
        let eps: Vec<Episode> = dates
            .iter()
            .enumerate()
            .map(|(i, d)| {
                ep(
                    &format!("c{i}"),
                    *d,
                    "rate_cut",
                    "policy_rate_tr",
                    Move::Down,
                )
            })
            .collect();
        let r = evaluate_pattern(&cut_pattern(), &eps, &h, day(2024, 12, 31));
        assert_eq!((r.held, r.tests.len()), (3, 3));
        // Three for three is good but still few cases: confident, not certain.
        assert!(r.reliability > 0.7 && r.weight_scale > 0.6, "{r:?}");
        let edges = pattern_edges(&[cut_pattern()], &[r]);
        assert_eq!(edges.len(), 1);
        assert!(edges[0].weight > 0.3 && edges[0].note.contains("held 3/3"));

        // Same cuts, but the lira did nothing unusual: the pattern fades out.
        let mut flat = HistoryStore::default();
        flat.series
            .insert("USDTRY".into(), series(0.001, None, 0.0));
        let r = evaluate_pattern(&cut_pattern(), &eps, &flat, day(2024, 12, 31));
        assert_eq!(r.held, 0);
        assert_eq!(r.weight_scale, 0.0);
        assert!(pattern_edges(&[cut_pattern()], &[r]).is_empty());
    }

    #[test]
    fn similar_episodes_match_on_map_points_and_show_outcomes() {
        let mut h = HistoryStore::default();
        h.series
            .insert("USDTRY".into(), series(0.001, Some(day(2022, 6, 2)), 0.10));
        let eps = vec![
            ep(
                "cut",
                day(2022, 6, 1),
                "rate_cut",
                "policy_rate_tr",
                Move::Down,
            ),
            ep(
                "hike",
                day(2023, 6, 1),
                "rate_hike",
                "policy_rate_tr",
                Move::Up,
            ),
            ep(
                "vote",
                day(2023, 5, 14),
                "election",
                "tr_election_cycle",
                Move::Up,
            ),
        ];
        let mem = EpisodeMemory::build(&eps, &[cut_pattern()], &h, day(2024, 12, 31));
        let seeds = [Seed {
            node_id: "policy_rate_tr".into(),
            direction: Move::Down,
            strength: 0.9,
        }];
        let sim = mem.similar(&seeds, 3);
        assert_eq!(sim.len(), 1);
        assert_eq!(sim[0].episode.id, "cut");
        let block = mem.prompt_block(&seeds, &["XAUTRY_G".into()], 3);
        assert!(block.contains("2022-06-01 episode cut"));
        assert!(block.contains("USDTRY +10."), "{block}");
        assert!(
            block.contains("Surprise cut weakens the lira: held 1/1"),
            "{block}"
        );
        // Nothing similar: no block at all.
        let other = [Seed {
            node_id: "oil_price".into(),
            direction: Move::Up,
            strength: 1.0,
        }];
        assert!(mem.prompt_block(&other, &[], 3).is_empty());
    }
}
