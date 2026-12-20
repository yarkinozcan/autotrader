//! Historical prices, episodes and patterns: download, cache, and turn into map rules and the
//! reasoner's episode memory (see `at_reason::knowledge`).
//!
//! Daily history comes from Yahoo Finance's chart endpoint (unofficial, free, no key), fetched at
//! start-up when the cache is older than `refresh_hours` and once a day after that. Each series is
//! cached as `<data_dir>/history/<name>.csv`, so a failed download keeps the previous data.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Context;
use at_core::HttpClient;
use at_reason::knowledge::{
    evaluate_pattern, parse_episodes, parse_patterns, pattern_edges, DailySeries, Episode,
    EpisodeMemory, HistoryStore, Pattern, PatternReport,
};
use at_reason::Edge;
use chrono::NaiveDate;
use serde::Deserialize;
use serde_json::Value;

/// `[knowledge]`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KnowledgeConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_episodes")]
    pub episodes: String,
    #[serde(default = "default_patterns")]
    pub patterns: String,
    /// Re-download history when the cache is older than this.
    #[serde(default = "default_refresh_hours")]
    pub refresh_hours: u64,
    /// Series to keep. Names should match universe symbols where possible.
    #[serde(default)]
    pub series: Vec<SeriesSpec>,
}

impl Default for KnowledgeConfig {
    fn default() -> Self {
        KnowledgeConfig {
            enabled: false,
            episodes: default_episodes(),
            patterns: default_patterns(),
            refresh_hours: default_refresh_hours(),
            series: Vec::new(),
        }
    }
}

fn default_episodes() -> String {
    "config/knowledge/episodes.toml".into()
}
fn default_patterns() -> String {
    "config/knowledge/patterns.toml".into()
}
fn default_refresh_hours() -> u64 {
    24
}

/// One history series: downloaded (`yahoo`) or the product of two others (`product_of`).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SeriesSpec {
    pub name: String,
    #[serde(default)]
    pub yahoo: Option<String>,
    #[serde(default)]
    pub product_of: Option<[String; 2]>,
    #[serde(default = "one")]
    pub scale: f64,
}

fn one() -> f64 {
    1.0
}

impl KnowledgeConfig {
    pub fn validate(&self) -> anyhow::Result<()> {
        let mut names = std::collections::BTreeSet::new();
        for s in &self.series {
            anyhow::ensure!(
                !s.name.is_empty()
                    && s.name
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '_'),
                "knowledge.series: invalid name {:?}",
                s.name
            );
            anyhow::ensure!(
                names.insert(s.name.clone()),
                "knowledge.series: duplicate {}",
                s.name
            );
            anyhow::ensure!(
                s.yahoo.is_some() != s.product_of.is_some(),
                "knowledge.series {}: set exactly one of yahoo or product_of",
                s.name
            );
            anyhow::ensure!(
                s.scale.is_finite() && s.scale > 0.0,
                "knowledge.series {}: scale > 0",
                s.name
            );
        }
        for s in &self.series {
            if let Some([a, b]) = &s.product_of {
                anyhow::ensure!(
                    names.contains(a) && names.contains(b),
                    "knowledge.series {}: product_of names unknown series",
                    s.name
                );
            }
        }
        Ok(())
    }

    pub fn load_episodes(&self) -> anyhow::Result<Vec<Episode>> {
        let text = std::fs::read_to_string(&self.episodes)
            .with_context(|| format!("reading {}", self.episodes))?;
        parse_episodes(&text).with_context(|| format!("in {}", self.episodes))
    }

    pub fn load_patterns(&self) -> anyhow::Result<Vec<Pattern>> {
        let text = std::fs::read_to_string(&self.patterns)
            .with_context(|| format!("reading {}", self.patterns))?;
        parse_patterns(&text).with_context(|| format!("in {}", self.patterns))
    }
}

/// 2010-01-01 00:00 UTC: history starts here (covers every episode on file).
const HISTORY_START: i64 = 1_262_304_000;

/// At least ~3 rows a week over the series' last year (trading days, not months).
pub fn is_daily(s: &DailySeries) -> bool {
    let Some(last) = s.last_date() else {
        return false;
    };
    let from = last - chrono::Duration::days(365);
    s.points.iter().filter(|(d, _)| *d > from).count() >= 150
}

/// A cached series is refreshed when it is missing, older than `refresh_hours`, or not daily
/// (e.g. monthly rows from an earlier download).
pub fn cache_needs_refresh(path: &Path, refresh_hours: u64) -> bool {
    let old = match std::fs::metadata(path).and_then(|m| m.modified()) {
        Ok(t) => t
            .elapsed()
            .map_or(true, |age| age.as_secs() > refresh_hours * 3600),
        Err(_) => true,
    };
    old || std::fs::read_to_string(path)
        .ok()
        .and_then(|t| DailySeries::from_csv(&t).ok())
        .is_none_or(|s| !is_daily(&s))
}

pub fn history_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("history")
}

/// Parse a Yahoo chart response (`interval=1d`) into daily closes, dated in the exchange's time
/// zone. Uses dividend/split-adjusted closes when present.
pub fn parse_yahoo_daily(body: &str) -> anyhow::Result<DailySeries> {
    let v: Value = serde_json::from_str(body).context("history: not JSON")?;
    let r = v.pointer("/chart/result/0").ok_or_else(|| {
        anyhow::anyhow!(
            "history: no chart result ({})",
            v.pointer("/chart/error/description")
                .and_then(Value::as_str)
                .unwrap_or("unknown error")
        )
    })?;
    let offset = r
        .pointer("/meta/gmtoffset")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let ts = r
        .get("timestamp")
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow::anyhow!("history: no timestamps"))?;
    let closes = r
        .pointer("/indicators/adjclose/0/adjclose")
        .or_else(|| r.pointer("/indicators/quote/0/close"))
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow::anyhow!("history: no closes"))?;
    let mut pts = Vec::new();
    for (t, c) in ts.iter().zip(closes) {
        let (Some(t), Some(c)) = (t.as_i64(), c.as_f64()) else {
            continue;
        };
        if let Some(d) = chrono::DateTime::from_timestamp(t + offset, 0) {
            pts.push((d.date_naive(), c));
        }
    }
    Ok(DailySeries::new(pts))
}

/// Download the series whose cache is older than `refresh_hours` (or missing), then rebuild the
/// derived ones. Failures are logged; the previous cache stays. Returns how many were updated.
pub async fn refresh_history(
    cfg: &KnowledgeConfig,
    http: &Arc<dyn HttpClient>,
    dir: &Path,
) -> usize {
    if let Err(e) = std::fs::create_dir_all(dir) {
        tracing::warn!(error = %e, "history: cannot create {}", dir.display());
        return 0;
    }
    let stale =
        |name: &str| cache_needs_refresh(&dir.join(format!("{name}.csv")), cfg.refresh_hours);
    let headers = vec![("User-Agent".to_string(), "Mozilla/5.0".to_string())];
    let mut updated = 0;
    for s in cfg
        .series
        .iter()
        .filter(|s| s.yahoo.is_some() && stale(&s.name))
    {
        let ticker = s.yahoo.as_deref().unwrap_or_default();
        // Explicit dates: with range=max Yahoo silently returns monthly rows instead of daily.
        let url = format!(
            "https://query1.finance.yahoo.com/v8/finance/chart/{ticker}?period1={HISTORY_START}&period2={}&interval=1d&events=split",
            chrono::Utc::now().timestamp()
        );
        let result = async {
            let resp = http.get(&url, &headers).await?;
            anyhow::ensure!(resp.status == 200, "HTTP {}", resp.status);
            let mut series = parse_yahoo_daily(&resp.body)?;
            if s.scale != 1.0 {
                series = DailySeries::new(
                    series
                        .points
                        .iter()
                        .map(|(d, v)| (*d, v * s.scale))
                        .collect(),
                );
            }
            anyhow::ensure!(
                series.points.len() > 30,
                "only {} days of data",
                series.points.len()
            );
            anyhow::ensure!(
                is_daily(&series),
                "the data is not daily (one row every few weeks); keeping the cached copy"
            );
            std::fs::write(dir.join(format!("{}.csv", s.name)), series.to_csv())?;
            Ok::<usize, anyhow::Error>(series.points.len())
        }
        .await;
        match result {
            Ok(n) => {
                updated += 1;
                tracing::debug!(series = %s.name, ticker, days = n, "history downloaded");
            }
            Err(e) => {
                tracing::warn!(series = %s.name, ticker, error = %format!("{e:#}"), "history download failed; keeping the cached copy")
            }
        }
        // Be gentle with the free endpoint.
        tokio::time::sleep(std::time::Duration::from_millis(400)).await;
    }
    // Derived series (e.g. gold in TRY per gram = gold USD/oz x USD/TRY / 31.1).
    for s in &cfg.series {
        if let Some([a, b]) = &s.product_of {
            let load = |n: &str| {
                std::fs::read_to_string(dir.join(format!("{n}.csv")))
                    .ok()
                    .and_then(|t| DailySeries::from_csv(&t).ok())
            };
            if let (Some(a), Some(b)) = (load(a), load(b)) {
                let p = DailySeries::product(&a, &b, s.scale);
                if !p.is_empty()
                    && std::fs::write(dir.join(format!("{}.csv", s.name)), p.to_csv()).is_ok()
                {
                    updated += 1;
                }
            }
        }
    }
    updated
}

/// Everything learned from history, for a given day.
pub struct Knowledge {
    pub memory: EpisodeMemory,
    pub reports: Vec<PatternReport>,
    pub edges: Vec<Edge>,
    pub series: usize,
}

/// Load the cached history, episodes and patterns; test the patterns; build the memory.
pub fn build_knowledge(
    cfg: &KnowledgeConfig,
    data_dir: &Path,
    today: NaiveDate,
) -> anyhow::Result<Knowledge> {
    let history = HistoryStore::load_dir(&history_dir(data_dir))?;
    let episodes = cfg.load_episodes()?;
    let patterns = cfg.load_patterns()?;
    let reports: Vec<PatternReport> = patterns
        .iter()
        .filter(|p| p.enabled)
        .map(|p| evaluate_pattern(p, &episodes, &history, today))
        .collect();
    let edges = pattern_edges(&patterns, &reports);
    let memory = EpisodeMemory::build(&episodes, &patterns, &history, today);
    Ok(Knowledge {
        memory,
        reports,
        edges,
        series: history.series.len(),
    })
}

/// Print how each pattern held up (the `patterns` command).
pub fn print_report(k: &Knowledge) {
    print!("{}", format_report(k));
}

/// How each pattern held up, as text.
pub fn format_report(k: &Knowledge) -> String {
    use std::fmt::Write as _;
    let mut out = String::new();
    let _ = writeln!(out, "history: {} series cached\n", k.series);
    let mut by_id: BTreeMap<&str, &PatternReport> = BTreeMap::new();
    for r in &k.reports {
        by_id.insert(&r.id, r);
    }
    for r in &k.reports {
        let status = if r.tests.is_empty() {
            "no data yet (rule off until tested)".to_string()
        } else if r.weight_scale <= 0.0 {
            "did not beat a coin flip: rule OFF".to_string()
        } else {
            format!("rule ON at {:.0}% strength", r.weight_scale * 100.0)
        };
        let _ = writeln!(
            out,
            "{}\n  held {}/{} times, reliability {:.0}%: {}",
            r.title,
            r.held,
            r.tests.len(),
            r.reliability * 100.0,
            status
        );
        for t in &r.tests {
            let _ = writeln!(
                out,
                "    {} {:<34} {:<9} {:>3}d {:>+7.1}% beyond drift  {}",
                t.date,
                t.episode,
                t.symbol,
                t.horizon_days,
                t.abnormal * 100.0,
                if t.held { "held" } else { "did not hold" }
            );
        }
        let _ = writeln!(out);
    }
    let _ = writeln!(
        out,
        "(\"beyond drift\" = the move minus that asset's typical move over the year before.)"
    );
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_yahoo_daily_history() {
        let body = include_str!("../tests/fixtures/yahoo_chart_daily_shape.json");
        let s = parse_yahoo_daily(body).unwrap();
        assert_eq!(s.points.len(), 3);
        // Istanbul (UTC+3) dates, adjusted closes, the null day skipped.
        assert_eq!(
            s.points[0],
            (NaiveDate::from_ymd_opt(2023, 5, 12).unwrap(), 19.60)
        );
        assert_eq!(s.points[2].0, NaiveDate::from_ymd_opt(2023, 5, 17).unwrap());
    }

    #[test]
    fn monthly_rows_are_not_daily_history() {
        let monthly = DailySeries::new(
            (1..=12)
                .map(|m| {
                    (
                        NaiveDate::from_ymd_opt(2025, m, 1).unwrap(),
                        30.0 + m as f64,
                    )
                })
                .collect(),
        );
        assert!(!is_daily(&monthly));
        let daily = DailySeries::new(
            at_reason::knowledge::weekdays(
                NaiveDate::from_ymd_opt(2025, 1, 1).unwrap(),
                NaiveDate::from_ymd_opt(2025, 12, 31).unwrap(),
            )
            .into_iter()
            .map(|d| (d, 30.0))
            .collect(),
        );
        assert!(is_daily(&daily));
    }

    #[test]
    fn a_fresh_but_monthly_cache_is_refreshed() {
        let dir = std::env::temp_dir().join(format!("hist-{}", at_core::new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("USDTRY.csv");
        assert!(cache_needs_refresh(&p, 24), "missing");
        let monthly = DailySeries::new(
            (1..=12)
                .map(|m| {
                    (
                        NaiveDate::from_ymd_opt(2025, m, 1).unwrap(),
                        30.0 + m as f64,
                    )
                })
                .collect(),
        );
        std::fs::write(&p, monthly.to_csv()).unwrap();
        assert!(cache_needs_refresh(&p, 24), "fresh file, but monthly");
        let daily = DailySeries::new(
            at_reason::knowledge::weekdays(
                NaiveDate::from_ymd_opt(2025, 1, 1).unwrap(),
                NaiveDate::from_ymd_opt(2025, 12, 31).unwrap(),
            )
            .into_iter()
            .map(|d| (d, 30.0))
            .collect(),
        );
        std::fs::write(&p, daily.to_csv()).unwrap();
        assert!(!cache_needs_refresh(&p, 24), "fresh and daily");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn series_specs_are_checked() {
        let mut c = KnowledgeConfig {
            series: vec![SeriesSpec {
                name: "A".into(),
                yahoo: Some("A".into()),
                product_of: None,
                scale: 1.0,
            }],
            ..KnowledgeConfig::default()
        };
        c.validate().unwrap();
        c.series.push(SeriesSpec {
            name: "B".into(),
            yahoo: None,
            product_of: Some(["A".into(), "Z".into()]),
            scale: 1.0,
        });
        assert!(c.validate().is_err());
    }
}
