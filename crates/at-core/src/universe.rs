//! Tradeable asset universe. Loaded from `[[universe.assets]]` in the app config.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssetClass {
    BistEquity,
    TefasFund,
    Gold,
    Commodity,
    Crypto,
    UsFuture,
    /// US-listed stocks and ETFs (e.g. QQQ as a Nasdaq-100 proxy).
    UsEquity,
    Fx,
}

/// Where an asset trades; drives the market calendar and broker routing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Venue {
    /// Borsa Istanbul equity market.
    Bist,
    /// TEFAS mutual fund platform (daily NAV, order cut-off).
    Tefas,
    /// Crypto exchanges, 24/7.
    Crypto,
    /// Spot gold, roughly 24/5.
    GoldSpot,
    /// CME Globex futures, roughly 23/5.
    CmeGlobex,
    /// Spot FX, roughly 24/5.
    Fx,
    /// US stock exchanges (NYSE/Nasdaq regular session 09:30-16:00 New York).
    UsEquity,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HedgeProxy {
    /// Symbol of a correlated asset that trades when this one's market is closed.
    pub symbol: String,
    /// Units of proxy notional per unit of this asset's notional.
    pub beta: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Asset {
    pub symbol: String,
    #[serde(default)]
    pub name: String,
    pub class: AssetClass,
    pub venue: Venue,
    /// ISO currency the asset is quoted in, e.g. "TRY" or "USD".
    pub currency: String,
    /// Quantities are rounded down to a multiple of this.
    #[serde(default = "default_lot")]
    pub lot_size: f64,
    /// Smallest order quantity accepted.
    #[serde(default)]
    pub min_qty: f64,
    /// Risk groups for concentration limits, e.g. ["crypto"], ["bist", "banks", "rate_sensitive"].
    #[serde(default)]
    pub groups: Vec<String>,
    #[serde(default)]
    pub hedge_proxy: Option<HedgeProxy>,
    #[serde(default = "default_true")]
    pub tradeable: bool,
    #[serde(default)]
    pub safe_haven: bool,
}

fn default_lot() -> f64 {
    1.0
}
fn default_true() -> bool {
    true
}

impl Asset {
    /// Round a quantity down to the lot size. Returns 0 if below min_qty.
    pub fn round_qty(&self, qty: f64) -> f64 {
        if !qty.is_finite() || qty <= 0.0 {
            return 0.0;
        }
        let lots = (qty / self.lot_size + 1e-9).floor();
        // Strip binary noise (3 * 0.1 = 0.30000000000000004) so a rounded quantity never
        // exceeds a cap by an ulp: keep two decimals beyond the lot size's precision.
        let decimals = ((-self.lot_size.log10()).ceil().max(0.0) as i32 + 2).min(12);
        let scale = 10f64.powi(decimals);
        let rounded = (lots * self.lot_size * scale).round() / scale;
        if rounded < self.min_qty.max(f64::EPSILON) {
            0.0
        } else {
            rounded
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UniverseConfig {
    pub base_currency: String,
    pub assets: Vec<Asset>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AssetUniverse {
    base_currency: String,
    assets: BTreeMap<String, Asset>,
}

impl AssetUniverse {
    pub fn new(base_currency: impl Into<String>, assets: Vec<Asset>) -> anyhow::Result<Self> {
        let mut map = BTreeMap::new();
        for a in assets {
            if a.lot_size <= 0.0 || !a.lot_size.is_finite() {
                anyhow::bail!("asset {}: lot_size must be > 0", a.symbol);
            }
            if map.insert(a.symbol.clone(), a.clone()).is_some() {
                anyhow::bail!("duplicate asset symbol {}", a.symbol);
            }
        }
        for a in map.values() {
            if let Some(p) = &a.hedge_proxy {
                if !map.contains_key(&p.symbol) {
                    anyhow::bail!(
                        "asset {}: hedge proxy {} not in universe",
                        a.symbol,
                        p.symbol
                    );
                }
            }
        }
        Ok(AssetUniverse {
            base_currency: base_currency.into(),
            assets: map,
        })
    }

    pub fn from_config(cfg: &UniverseConfig) -> anyhow::Result<Self> {
        Self::new(cfg.base_currency.clone(), cfg.assets.clone())
    }

    pub fn base_currency(&self) -> &str {
        &self.base_currency
    }

    pub fn get(&self, symbol: &str) -> Option<&Asset> {
        self.assets.get(symbol)
    }

    pub fn contains(&self, symbol: &str) -> bool {
        self.assets.contains_key(symbol)
    }

    /// Sorted by symbol.
    pub fn iter(&self) -> impl Iterator<Item = &Asset> {
        self.assets.values()
    }

    pub fn in_group<'a>(&'a self, group: &'a str) -> impl Iterator<Item = &'a Asset> + 'a {
        self.assets
            .values()
            .filter(move |a| a.groups.iter().any(|g| g == group))
    }

    pub fn safe_havens(&self) -> impl Iterator<Item = &Asset> {
        self.assets.values().filter(|a| a.safe_haven)
    }
}
