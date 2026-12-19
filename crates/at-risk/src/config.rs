//! Risk configuration: every number the gatekeeper uses lives here, validated once at start-up.

use std::collections::BTreeMap;

use at_core::{CatalystType, EventState, TradingMode, Venue};
use serde::{Deserialize, Serialize};

/// Per-event-state trading policy (`[risk.state.rumor|developing|confirmed]`).
#[derive(Deserialize, Serialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct StatePolicy {
    /// Signals below this confidence are rejected.
    pub min_confidence: f64,
    /// Largest share of a held position a single bearish signal may sell (scaled by confidence).
    pub max_reduce_fraction: f64,
    /// Whether bullish signals may open or add to positions at all.
    pub allow_increase: bool,
    /// Largest added position weight (fraction of equity) for a bullish signal (scaled by confidence).
    pub max_increase_weight: f64,
}

impl StatePolicy {
    fn new(
        min_confidence: f64,
        max_reduce_fraction: f64,
        allow_increase: bool,
        max_increase_weight: f64,
    ) -> Self {
        StatePolicy {
            min_confidence,
            max_reduce_fraction,
            allow_increase,
            max_increase_weight,
        }
    }
}

impl Default for StatePolicy {
    /// Most restrictive policy: nothing is allowed to increase and confidence must be perfect.
    fn default() -> Self {
        StatePolicy::new(1.0, 0.0, false, 0.0)
    }
}

/// The three tradeable event states.
#[derive(Deserialize, Serialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct StatePolicies {
    pub rumor: StatePolicy,
    pub developing: StatePolicy,
    pub confirmed: StatePolicy,
}

impl Default for StatePolicies {
    fn default() -> Self {
        StatePolicies {
            rumor: StatePolicy::new(0.6, 0.30, false, 0.0),
            developing: StatePolicy::new(0.5, 0.60, true, 0.03),
            confirmed: StatePolicy::new(0.4, 1.00, true, 0.08),
        }
    }
}

impl StatePolicies {
    /// Policy for a state. `Debunked` has no policy (signals on it are always rejected).
    pub fn for_state(&self, state: EventState) -> Option<&StatePolicy> {
        match state {
            EventState::Rumor => Some(&self.rumor),
            EventState::Developing => Some(&self.developing),
            EventState::Confirmed => Some(&self.confirmed),
            EventState::Debunked => None,
        }
    }
}

/// One destination for the proceeds of a bearish reduction.
#[derive(Deserialize, Serialize, Clone, Debug, PartialEq)]
pub struct RotationTarget {
    pub symbol: String,
    /// Share of the reduction proceeds to buy into `symbol`, in (0, 1].
    pub fraction: f64,
}

/// Snake-case key of a catalyst, as used in `[risk.rotation]`.
pub fn catalyst_key(c: CatalystType) -> &'static str {
    match c {
        CatalystType::Technology => "technology",
        CatalystType::MonetaryPolicy => "monetary_policy",
        CatalystType::Geopolitical => "geopolitical",
        CatalystType::Political => "political",
        CatalystType::Regulatory => "regulatory",
        CatalystType::Corporate => "corporate",
        CatalystType::Macro => "macro",
        CatalystType::Other => "other",
    }
}

const CATALYST_KEYS: [&str; 8] = [
    "technology",
    "monetary_policy",
    "geopolitical",
    "political",
    "regulatory",
    "corporate",
    "macro",
    "other",
];

/// Snake-case key of a venue, as used in `max_quote_age_secs_by_venue`.
pub fn venue_key(v: Venue) -> &'static str {
    match v {
        Venue::Bist => "bist",
        Venue::Tefas => "tefas",
        Venue::Crypto => "crypto",
        Venue::GoldSpot => "gold_spot",
        Venue::CmeGlobex => "cme_globex",
        Venue::Fx => "fx",
        Venue::UsEquity => "us_equity",
    }
}

const VENUE_KEYS: [&str; 7] = [
    "bist",
    "tefas",
    "crypto",
    "gold_spot",
    "cme_globex",
    "fx",
    "us_equity",
];

/// Complete risk configuration (`[risk]`).
#[derive(Deserialize, Serialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct RiskConfig {
    // --- freshness -------------------------------------------------------------------------
    /// Maximum age of an urgent signal.
    pub max_signal_age_secs_urgent: u64,
    /// Maximum age of a normal signal.
    pub max_signal_age_secs_normal: u64,
    /// Maximum quote age while the venue is open.
    pub max_quote_age_secs: u64,
    /// Per-venue override of `max_quote_age_secs` (keys: bist, tefas, crypto, gold_spot, cme_globex, fx).
    /// TEFAS publishes one NAV per day, so it needs a long window.
    pub max_quote_age_secs_by_venue: BTreeMap<String, u64>,
    /// Safety valve: even a closed venue's last quote must be younger than this.
    pub max_closed_quote_age_secs: u64,
    /// Tolerated clock skew when comparing timestamps from other components.
    pub max_clock_skew_secs: u64,
    /// Quotes whose (ask - bid) / mid exceeds this are treated as unreliable.
    pub max_spread_fraction: f64,

    // --- policy ----------------------------------------------------------------------------
    pub state: StatePolicies,

    // --- limits ----------------------------------------------------------------------------
    /// Post-trade |position| / equity ceiling per asset.
    pub max_position_weight: f64,
    /// Ceiling on gross exposure per asset group, as a fraction of equity (e.g. crypto 0.30).
    pub max_group_weight: BTreeMap<String, f64>,
    /// Ceiling on gross exposure attributed to one event, as a fraction of equity.
    pub max_event_fraction: f64,
    /// Ceiling on traded notional per Istanbul day, as a fraction of equity.
    pub max_daily_turnover: f64,
    /// Ceiling on emitted orders in any rolling hour.
    pub max_orders_per_hour: u32,
    /// Share of equity that buys may never consume (cash buffer for fees and slippage).
    pub cash_reserve_fraction: f64,
    /// No trade opposite to the last one on a symbol within this many hours, unless Confirmed.
    pub cooldown_hours: u32,

    // --- rotation and hedging --------------------------------------------------------------
    /// Catalyst key -> where to park the proceeds of a bearish reduction.
    pub rotation: BTreeMap<String, Vec<RotationTarget>>,
    /// Rotation buys are scheduled this long after the reduction so the sale settles first.
    pub rotation_delay_secs: u64,
    /// Enables proxy hedges (short positions). Everything else stays long-only.
    pub allow_short_hedges: bool,
    /// Multiplier on the beta-weighted hedge notional.
    pub hedge_ratio: f64,

    // --- price protection and expiry -------------------------------------------------------
    pub band_urgent: f64,
    pub band_normal: f64,
    /// Wide band for Reduce/Unwind intents scheduled for a later open: they must survive an opening gap.
    pub band_scheduled_reduce: f64,
    pub ttl_urgent_secs: u64,
    pub ttl_normal_secs: u64,
    /// Lifetime of a scheduled intent, counted from its `not_before`.
    pub ttl_scheduled_secs: u64,
    /// Refuse to schedule further than this many days ahead (a calendar bug would otherwise park orders forever).
    pub max_schedule_days: u32,

    // --- circuit breakers ------------------------------------------------------------------
    pub max_daily_drawdown: f64,
    pub max_weekly_drawdown: f64,
    /// Mode entered when a breaker trips. `reduce_only` or `halted`.
    pub breaker_mode: TradingMode,
    /// When true, a tripped breaker resets at the next Istanbul day (daily) or week (weekly).
    pub auto_resume: bool,

    // --- source backing --------------------------------------------------------------------
    /// Scale trade size by how well the event is backed (combined source credibility).
    pub credibility_sizing: CredibilitySizing,
}

/// Size multiplier from an event's combined source credibility `c`:
/// `c <= floor` -> `min_factor`; `c >= full_at` -> 1; linear in between.
/// A story backed only by weak sources trades a fraction of what a well-backed one does.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct CredibilitySizing {
    pub enabled: bool,
    pub floor: f64,
    pub full_at: f64,
    pub min_factor: f64,
}

impl Default for CredibilitySizing {
    fn default() -> Self {
        CredibilitySizing {
            enabled: true,
            floor: 0.3,
            full_at: 0.9,
            min_factor: 0.25,
        }
    }
}

impl CredibilitySizing {
    /// Multiplier in `[min_factor, 1]`; 1 when disabled. Non-finite credibility counts as `floor`.
    pub fn factor(&self, credibility: f64) -> f64 {
        if !self.enabled {
            return 1.0;
        }
        let c = if credibility.is_finite() {
            credibility
        } else {
            self.floor
        };
        if c >= self.full_at {
            1.0
        } else if c <= self.floor {
            self.min_factor
        } else {
            self.min_factor
                + (1.0 - self.min_factor) * (c - self.floor) / (self.full_at - self.floor)
        }
    }

    fn validate(&self) -> anyhow::Result<()> {
        frac("credibility_sizing.floor", self.floor)?;
        frac("credibility_sizing.full_at", self.full_at)?;
        open_frac("credibility_sizing.min_factor", self.min_factor)?;
        if self.full_at <= self.floor {
            anyhow::bail!("risk.credibility_sizing.full_at must be above floor");
        }
        Ok(())
    }
}

impl Default for RiskConfig {
    fn default() -> Self {
        RiskConfig {
            max_signal_age_secs_urgent: 120,
            max_signal_age_secs_normal: 1800,
            max_quote_age_secs: 900,
            max_quote_age_secs_by_venue: BTreeMap::new(),
            max_closed_quote_age_secs: 5 * 86_400,
            max_clock_skew_secs: 60,
            max_spread_fraction: 0.05,
            state: StatePolicies::default(),
            max_position_weight: 0.25,
            max_group_weight: BTreeMap::from([
                ("crypto".to_string(), 0.30),
                ("bist".to_string(), 0.60),
            ]),
            max_event_fraction: 0.15,
            max_daily_turnover: 0.5,
            max_orders_per_hour: 20,
            cash_reserve_fraction: 0.02,
            cooldown_hours: 24,
            rotation: BTreeMap::new(),
            rotation_delay_secs: 30,
            allow_short_hedges: false,
            hedge_ratio: 1.0,
            band_urgent: 0.03,
            band_normal: 0.01,
            band_scheduled_reduce: 0.10,
            ttl_urgent_secs: 30 * 60,
            ttl_normal_secs: 24 * 3600,
            ttl_scheduled_secs: 24 * 3600,
            max_schedule_days: 10,
            max_daily_drawdown: 0.03,
            max_weekly_drawdown: 0.07,
            breaker_mode: TradingMode::ReduceOnly,
            auto_resume: false,
            credibility_sizing: CredibilitySizing::default(),
        }
    }
}

fn frac(name: &str, v: f64) -> anyhow::Result<()> {
    if !(0.0..=1.0).contains(&v) {
        anyhow::bail!("risk.{name} must be within [0, 1], got {v}");
    }
    Ok(())
}

fn open_frac(name: &str, v: f64) -> anyhow::Result<()> {
    if !(v > 0.0 && v <= 1.0) {
        anyhow::bail!("risk.{name} must be within (0, 1], got {v}");
    }
    Ok(())
}

fn positive(name: &str, v: u64) -> anyhow::Result<()> {
    if v == 0 {
        anyhow::bail!("risk.{name} must be > 0");
    }
    Ok(())
}

impl RiskConfig {
    /// Parse a TOML document containing a top-level `[risk]` table. A missing table yields the defaults.
    pub fn from_toml_str(s: &str) -> anyhow::Result<Self> {
        #[derive(Deserialize, Default)]
        #[serde(default)]
        struct Root {
            risk: RiskConfig,
        }
        let root: Root = toml::from_str(s)?;
        root.risk.validate()?;
        Ok(root.risk)
    }

    /// Reject every configuration that could make the gatekeeper unsafe or incoherent.
    pub fn validate(&self) -> anyhow::Result<()> {
        self.credibility_sizing.validate()?;
        positive(
            "max_signal_age_secs_urgent",
            self.max_signal_age_secs_urgent,
        )?;
        positive(
            "max_signal_age_secs_normal",
            self.max_signal_age_secs_normal,
        )?;
        positive("max_quote_age_secs", self.max_quote_age_secs)?;
        positive("max_closed_quote_age_secs", self.max_closed_quote_age_secs)?;
        positive("ttl_urgent_secs", self.ttl_urgent_secs)?;
        positive("ttl_normal_secs", self.ttl_normal_secs)?;
        positive("ttl_scheduled_secs", self.ttl_scheduled_secs)?;
        if self.max_signal_age_secs_urgent > self.max_signal_age_secs_normal {
            anyhow::bail!("risk: urgent signal age limit must not exceed the normal one");
        }
        if self.max_schedule_days == 0 || self.max_schedule_days > 60 {
            anyhow::bail!("risk.max_schedule_days must be within [1, 60]");
        }
        if self.max_clock_skew_secs > 3600 {
            anyhow::bail!("risk.max_clock_skew_secs must be <= 3600");
        }
        open_frac("max_spread_fraction", self.max_spread_fraction)?;
        for (k, v) in &self.max_quote_age_secs_by_venue {
            if !VENUE_KEYS.contains(&k.as_str()) {
                anyhow::bail!("risk.max_quote_age_secs_by_venue: unknown venue '{k}' (expected one of {VENUE_KEYS:?})");
            }
            positive("max_quote_age_secs_by_venue.*", *v)?;
        }

        for (name, p) in [
            ("state.rumor", &self.state.rumor),
            ("state.developing", &self.state.developing),
            ("state.confirmed", &self.state.confirmed),
        ] {
            frac(&format!("{name}.min_confidence"), p.min_confidence)?;
            frac(
                &format!("{name}.max_reduce_fraction"),
                p.max_reduce_fraction,
            )?;
            frac(
                &format!("{name}.max_increase_weight"),
                p.max_increase_weight,
            )?;
            if p.max_increase_weight > self.max_position_weight {
                anyhow::bail!("risk.{name}.max_increase_weight exceeds max_position_weight");
            }
        }
        let (r, d, c) = (
            &self.state.rumor,
            &self.state.developing,
            &self.state.confirmed,
        );
        if !(r.max_reduce_fraction <= d.max_reduce_fraction
            && d.max_reduce_fraction <= c.max_reduce_fraction)
        {
            anyhow::bail!(
                "risk.state: max_reduce_fraction must satisfy rumor <= developing <= confirmed"
            );
        }
        if !(r.max_increase_weight <= d.max_increase_weight
            && d.max_increase_weight <= c.max_increase_weight)
        {
            anyhow::bail!(
                "risk.state: max_increase_weight must satisfy rumor <= developing <= confirmed"
            );
        }
        if !(r.min_confidence >= d.min_confidence && d.min_confidence >= c.min_confidence) {
            anyhow::bail!(
                "risk.state: min_confidence must satisfy rumor >= developing >= confirmed"
            );
        }
        if (r.allow_increase && !d.allow_increase) || (d.allow_increase && !c.allow_increase) {
            anyhow::bail!("risk.state: allow_increase must not be granted to a weaker state only");
        }

        open_frac("max_position_weight", self.max_position_weight)?;
        for (g, w) in &self.max_group_weight {
            open_frac(&format!("max_group_weight.{g}"), *w)?;
        }
        open_frac("max_event_fraction", self.max_event_fraction)?;
        open_frac("max_daily_turnover", self.max_daily_turnover)?;
        if self.max_orders_per_hour == 0 {
            anyhow::bail!("risk.max_orders_per_hour must be >= 1");
        }
        if !(0.0..1.0).contains(&self.cash_reserve_fraction) {
            anyhow::bail!("risk.cash_reserve_fraction must be within [0, 1)");
        }
        if self.cooldown_hours > 24 * 30 {
            anyhow::bail!("risk.cooldown_hours must be <= 720");
        }

        if !(0.0..=2.0).contains(&self.hedge_ratio) {
            anyhow::bail!("risk.hedge_ratio must be within [0, 2]");
        }
        for (cat, targets) in &self.rotation {
            if !CATALYST_KEYS.contains(&cat.as_str()) {
                anyhow::bail!(
                    "risk.rotation: unknown catalyst '{cat}' (expected one of {CATALYST_KEYS:?})"
                );
            }
            let mut sum = 0.0;
            for t in targets {
                if t.symbol.trim().is_empty() {
                    anyhow::bail!("risk.rotation.{cat}: empty symbol");
                }
                open_frac(&format!("rotation.{cat}.fraction"), t.fraction)?;
                sum += t.fraction;
            }
            if sum > 1.0 + 1e-9 {
                anyhow::bail!("risk.rotation.{cat}: fractions sum to {sum} > 1");
            }
        }

        for (name, b) in [
            ("band_urgent", self.band_urgent),
            ("band_normal", self.band_normal),
        ] {
            if !(b > 0.0 && b < 0.5) {
                anyhow::bail!("risk.{name} must be within (0, 0.5), got {b}");
            }
        }
        if !(self.band_scheduled_reduce > 0.0 && self.band_scheduled_reduce <= 0.5) {
            anyhow::bail!(
                "risk.band_scheduled_reduce must be within (0, 0.5], got {}",
                self.band_scheduled_reduce
            );
        }
        open_frac("max_daily_drawdown", self.max_daily_drawdown)?;
        open_frac("max_weekly_drawdown", self.max_weekly_drawdown)?;
        if self.max_weekly_drawdown < self.max_daily_drawdown {
            anyhow::bail!("risk: max_weekly_drawdown must be >= max_daily_drawdown");
        }
        if self.breaker_mode == TradingMode::Normal {
            anyhow::bail!("risk.breaker_mode must be reduce_only or halted");
        }
        Ok(())
    }

    /// Quote age limit (seconds) for an open venue.
    pub fn quote_age_limit(&self, venue: Venue) -> u64 {
        self.max_quote_age_secs_by_venue
            .get(venue_key(venue))
            .copied()
            .unwrap_or(self.max_quote_age_secs)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_is_valid() {
        RiskConfig::default().validate().unwrap();
    }

    #[test]
    fn rejects_out_of_range_and_nan() {
        let mut c = RiskConfig::default();
        c.max_position_weight = 1.5;
        assert!(c.validate().is_err());
        let mut c = RiskConfig::default();
        c.max_event_fraction = f64::NAN;
        assert!(c.validate().is_err());
        let mut c = RiskConfig::default();
        c.max_daily_turnover = 0.0;
        assert!(c.validate().is_err());
    }

    #[test]
    fn rejects_misordered_state_caps() {
        let mut c = RiskConfig::default();
        c.state.rumor.max_increase_weight = 0.05;
        assert!(c
            .validate()
            .unwrap_err()
            .to_string()
            .contains("max_increase_weight"));
        let mut c = RiskConfig::default();
        c.state.developing.max_reduce_fraction = 0.1;
        assert!(c.validate().is_err());
        let mut c = RiskConfig::default();
        c.state.confirmed.min_confidence = 0.9;
        assert!(c.validate().is_err());
        let mut c = RiskConfig::default();
        c.state.rumor.allow_increase = true;
        c.state.developing.allow_increase = false;
        assert!(c.validate().is_err());
    }

    #[test]
    fn rejects_bad_breakers_rotation_and_keys() {
        let mut c = RiskConfig::default();
        c.breaker_mode = TradingMode::Normal;
        assert!(c.validate().is_err());
        let mut c = RiskConfig::default();
        c.max_weekly_drawdown = 0.01;
        assert!(c.validate().is_err());
        let mut c = RiskConfig::default();
        c.rotation.insert("nonsense".into(), vec![]);
        assert!(c.validate().is_err());
        let mut c = RiskConfig::default();
        c.rotation.insert(
            "geopolitical".into(),
            vec![
                RotationTarget {
                    symbol: "A".into(),
                    fraction: 0.7,
                },
                RotationTarget {
                    symbol: "B".into(),
                    fraction: 0.7,
                },
            ],
        );
        assert!(c.validate().is_err());
        let mut c = RiskConfig::default();
        c.max_quote_age_secs_by_venue.insert("mars".into(), 5);
        assert!(c.validate().is_err());
        let mut c = RiskConfig::default();
        c.band_normal = 0.0;
        assert!(c.validate().is_err());
        let mut c = RiskConfig::default();
        c.band_scheduled_reduce = 0.51;
        assert!(c.validate().is_err());
        c.band_scheduled_reduce = 0.0;
        assert!(c.validate().is_err());
    }

    #[test]
    fn parses_partial_toml_with_defaults() {
        let c = RiskConfig::from_toml_str(
            r#"
            [risk]
            max_position_weight = 0.2
            [risk.state.rumor]
            min_confidence = 0.7
            [risk.rotation]
            geopolitical = [{ symbol = "XAUTRY_G", fraction = 0.5 }]
            "#,
        )
        .unwrap();
        assert_eq!(c.max_position_weight, 0.2);
        assert_eq!(c.state.rumor.min_confidence, 0.7);
        // unspecified keys inside a present table fall back to the StatePolicy default (most restrictive)
        assert!(!c.state.rumor.allow_increase);
        assert_eq!(c.rotation["geopolitical"][0].symbol, "XAUTRY_G");
        assert_eq!(c.max_orders_per_hour, 20);
    }

    #[test]
    fn empty_document_gives_defaults() {
        assert_eq!(
            RiskConfig::from_toml_str("").unwrap(),
            RiskConfig::default()
        );
    }

    #[test]
    fn venue_override_lookup() {
        let mut c = RiskConfig::default();
        c.max_quote_age_secs_by_venue.insert("tefas".into(), 99);
        assert_eq!(c.quote_age_limit(Venue::Tefas), 99);
        assert_eq!(c.quote_age_limit(Venue::Bist), 900);
    }
}

#[cfg(test)]
mod credibility_sizing_tests {
    use super::CredibilitySizing;

    #[test]
    fn factor_is_monotonic_and_bounded() {
        let c = CredibilitySizing::default();
        assert_eq!(c.factor(0.1), 0.25);
        assert_eq!(c.factor(0.3), 0.25);
        assert_eq!(c.factor(0.9), 1.0);
        assert_eq!(c.factor(1.0), 1.0);
        assert!((c.factor(0.6) - 0.625).abs() < 1e-12);
        assert_eq!(c.factor(f64::NAN), 0.25);
        let off = CredibilitySizing {
            enabled: false,
            ..CredibilitySizing::default()
        };
        assert_eq!(off.factor(0.0), 1.0);
        let mut prev = 0.0;
        for i in 0..=100 {
            let f = c.factor(i as f64 / 100.0);
            assert!(f >= prev && (0.25..=1.0).contains(&f));
            prev = f;
        }
    }

    #[test]
    fn invalid_settings_rejected() {
        let bad = CredibilitySizing {
            floor: 0.9,
            full_at: 0.5,
            ..CredibilitySizing::default()
        };
        assert!(bad.validate().is_err());
        let zero = CredibilitySizing {
            min_factor: 0.0,
            ..CredibilitySizing::default()
        };
        assert!(zero.validate().is_err());
    }
}
