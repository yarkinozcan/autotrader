//! Configuration for the execution layer (`[execution]`, `[execution.calendar]`, `[execution.paper]`).

use std::collections::{BTreeMap, BTreeSet};

use at_core::Venue;
use chrono::NaiveDate;
use serde::{Deserialize, Serialize};

/// Execution mode. `Live` is only honoured together with the environment acknowledgement
/// (see [`crate::live_lock`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecMode {
    /// Simulated money only. Live adapters are refused.
    #[default]
    Paper,
    /// Real money may move. Requires `AUTOTRADER_LIVE_ACK`.
    Live,
}

/// Top-level execution config, the `[execution]` table.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ExecConfig {
    /// "paper" (default) or "live".
    pub mode: ExecMode,
    /// Starting cash of the engine's ledger in the base currency. Must equal the paper broker's
    /// `paper.starting_cash` or reconciliation reports a cash mismatch.
    pub starting_cash: f64,
    /// Normal-urgency orders above this notional (base currency) are split into TWAP slices.
    pub twap_threshold: f64,
    /// Number of TWAP slices (1 disables TWAP).
    pub twap_slices: u32,
    /// Seconds between TWAP slice releases.
    pub twap_interval_secs: u64,
    /// Retries after the first failed broker call (total attempts = 1 + max_retries).
    pub max_retries: u32,
    /// Base backoff between retries in milliseconds, doubled per retry (capped at 30 s). 0 = no sleep.
    pub retry_backoff_ms: u64,
    /// Absolute quantity tolerance used by reconciliation.
    pub qty_tolerance: f64,
    /// Absolute cash tolerance (base currency) used by reconciliation.
    pub cash_tolerance: f64,
    /// Trading calendar settings.
    pub calendar: CalendarConfig,
    /// Paper broker settings.
    pub paper: PaperConfig,
}

impl Default for ExecConfig {
    fn default() -> Self {
        ExecConfig {
            mode: ExecMode::Paper,
            starting_cash: 1_000_000.0,
            twap_threshold: 250_000.0,
            twap_slices: 5,
            twap_interval_secs: 300,
            max_retries: 3,
            retry_backoff_ms: 250,
            qty_tolerance: 1e-9,
            cash_tolerance: 0.01,
            calendar: CalendarConfig::default(),
            paper: PaperConfig::default(),
        }
    }
}

impl ExecConfig {
    /// Reject configurations that could not trade safely.
    pub fn validate(&self) -> anyhow::Result<()> {
        if !self.starting_cash.is_finite() || self.starting_cash < 0.0 {
            anyhow::bail!("execution.starting_cash must be finite and >= 0");
        }
        if !self.twap_threshold.is_finite() || self.twap_threshold <= 0.0 {
            anyhow::bail!("execution.twap_threshold must be finite and > 0");
        }
        if self.twap_slices == 0 {
            anyhow::bail!("execution.twap_slices must be >= 1");
        }
        if !self.qty_tolerance.is_finite() || self.qty_tolerance < 0.0 {
            anyhow::bail!("execution.qty_tolerance must be finite and >= 0");
        }
        if !self.cash_tolerance.is_finite() || self.cash_tolerance < 0.0 {
            anyhow::bail!("execution.cash_tolerance must be finite and >= 0");
        }
        self.paper.validate()
    }
}

/// `[execution.calendar]`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CalendarConfig {
    /// BIST/TEFAS closed days (ISO dates, `"YYYY-MM-DD"`). Defaults to the fixed-date Turkish public
    /// holidays of 2026 and 2027 only; religious holidays move yearly and must be added from the
    /// official Borsa Istanbul calendar.
    pub bist_holidays: Vec<NaiveDate>,
    /// BIST half days (session closes 13:00). A date listed in both lists is a full holiday.
    pub half_days: Vec<NaiveDate>,
    /// TEFAS order cut-off, `"HH:MM"` Istanbul time.
    pub tefas_cutoff: String,
    /// US stock market closed days (New York dates, `"YYYY-MM-DD"`), e.g. from the NYSE holiday
    /// list. Empty by default: a holiday then just looks like a quiet day with stale quotes.
    pub us_holidays: Vec<NaiveDate>,
}

/// Fixed-date Turkish public holidays (month, day). Religious holidays are deliberately absent.
const FIXED_HOLIDAYS: [(u32, u32); 7] =
    [(1, 1), (4, 23), (5, 1), (5, 19), (7, 15), (8, 30), (10, 29)];

impl Default for CalendarConfig {
    fn default() -> Self {
        let bist_holidays = [2026, 2027]
            .iter()
            .flat_map(|y| {
                FIXED_HOLIDAYS
                    .iter()
                    .filter_map(move |(m, d)| NaiveDate::from_ymd_opt(*y, *m, *d))
            })
            .collect();
        CalendarConfig {
            bist_holidays,
            half_days: Vec::new(),
            tefas_cutoff: "13:30".to_string(),
            us_holidays: Vec::new(),
        }
    }
}

/// `[execution.paper]`. Fee and slippage values are illustrative defaults, not broker quotes.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PaperConfig {
    /// Starting cash in the base currency.
    pub starting_cash: f64,
    /// Fee in basis points of notional per venue.
    pub fee_bps: BTreeMap<Venue, f64>,
    /// Fee for venues missing from `fee_bps`.
    pub default_fee_bps: f64,
    /// Half spread applied around last/mid when the quote has no bid/ask.
    pub half_spread_bps: f64,
    /// Adverse slippage on every fill.
    pub slippage_bps: f64,
    /// Additional adverse slippage for IOC (urgent) orders.
    pub urgent_extra_slippage_bps: f64,
    /// Quotes older than this are not filled against (TEFAS NAV quotes are exempt).
    pub max_quote_age_secs: i64,
    /// Per-venue override of `max_quote_age_secs`, e.g. `{ bist = 1800 }` for a 15-minute-delayed
    /// feed whose quotes are stamped with the real (delayed) trade time.
    pub max_quote_age_secs_by_venue: BTreeMap<Venue, i64>,
    /// Venues priced by a delayed feed. Orders there fill only against a quote stamped at or after
    /// the moment the order was placed, and the market must have been open at that quote's time.
    /// The fill therefore arrives late (by the feed delay) but at an honest price: the app never
    /// trades on a price from before its own decision.
    pub delayed_venues: BTreeSet<Venue>,
}

impl Default for PaperConfig {
    fn default() -> Self {
        PaperConfig {
            starting_cash: 1_000_000.0,
            fee_bps: BTreeMap::from([
                (Venue::Bist, 10.0),
                (Venue::Tefas, 0.0),
                (Venue::Crypto, 20.0),
                (Venue::GoldSpot, 15.0),
                (Venue::CmeGlobex, 2.0),
                (Venue::Fx, 5.0),
                (Venue::UsEquity, 1.0),
            ]),
            default_fee_bps: 10.0,
            half_spread_bps: 5.0,
            slippage_bps: 5.0,
            urgent_extra_slippage_bps: 10.0,
            max_quote_age_secs: 900,
            max_quote_age_secs_by_venue: BTreeMap::new(),
            delayed_venues: BTreeSet::new(),
        }
    }
}

impl PaperConfig {
    /// Oldest quote this venue may be filled against, in seconds.
    pub fn max_quote_age_for(&self, venue: Venue) -> i64 {
        self.max_quote_age_secs_by_venue
            .get(&venue)
            .copied()
            .unwrap_or(self.max_quote_age_secs)
    }

    /// Fee rate for a venue in basis points.
    pub fn fee_bps_for(&self, venue: Venue) -> f64 {
        self.fee_bps
            .get(&venue)
            .copied()
            .unwrap_or(self.default_fee_bps)
    }

    /// Reject non-finite or negative values.
    pub fn validate(&self) -> anyhow::Result<()> {
        let non_neg = |name: &str, v: f64| -> anyhow::Result<()> {
            if v.is_finite() && v >= 0.0 {
                Ok(())
            } else {
                anyhow::bail!("execution.paper.{name} must be finite and >= 0")
            }
        };
        non_neg("starting_cash", self.starting_cash)?;
        non_neg("default_fee_bps", self.default_fee_bps)?;
        non_neg("half_spread_bps", self.half_spread_bps)?;
        non_neg("slippage_bps", self.slippage_bps)?;
        non_neg("urgent_extra_slippage_bps", self.urgent_extra_slippage_bps)?;
        for (venue, bps) in &self.fee_bps {
            non_neg(&format!("fee_bps.{venue:?}"), *bps)?;
        }
        if self.max_quote_age_secs <= 0 {
            anyhow::bail!("execution.paper.max_quote_age_secs must be > 0");
        }
        for (venue, secs) in &self.max_quote_age_secs_by_venue {
            if *secs <= 0 {
                anyhow::bail!("execution.paper.max_quote_age_secs_by_venue.{venue:?} must be > 0");
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_validate_and_have_only_fixed_holidays() {
        let c = ExecConfig::default();
        c.validate().unwrap();
        assert_eq!(c.calendar.bist_holidays.len(), 14);
        assert_eq!(c.mode, ExecMode::Paper);
    }

    #[test]
    fn invalid_values_rejected() {
        let c = ExecConfig {
            starting_cash: f64::NAN,
            ..Default::default()
        };
        assert!(c.validate().is_err());
        let c = ExecConfig {
            twap_slices: 0,
            ..Default::default()
        };
        assert!(c.validate().is_err());
        let mut c = ExecConfig::default();
        c.paper.slippage_bps = -1.0;
        assert!(c.validate().is_err());
    }

    #[test]
    fn unknown_keys_are_rejected() {
        let r: Result<ExecConfig, _> = toml::from_str("twap_slicez = 3");
        assert!(r.is_err());
    }
}
