//! The application config: one TOML file whose top-level tables are the per-crate sections.

use std::path::Path;

use anyhow::Context;
use at_core::{AssetUniverse, Timestamp, UniverseConfig};
use at_exec::ExecConfig;
use at_ingest::IngestConfig;
use at_platform::PlatformConfig;
use at_reason::{ExposureGraph, ReasonConfig};
use at_risk::RiskConfig;
use at_verify::VerifyConfig;
use serde::Deserialize;

/// Whole-file config. Unknown top-level tables are rejected so a misspelt section can't be
/// silently ignored (and its safety settings silently defaulted).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AppConfig {
    pub universe: UniverseConfig,
    /// Path to the exposure graph TOML, relative to the working directory.
    #[serde(default = "default_graph_path")]
    pub graph_path: String,
    #[serde(default)]
    pub ingest: IngestConfig,
    #[serde(default)]
    pub verify: VerifyConfig,
    #[serde(default)]
    pub reasoning: ReasonConfig,
    #[serde(default)]
    pub risk: RiskConfig,
    #[serde(default)]
    pub execution: ExecConfig,
    #[serde(default)]
    pub platform: PlatformConfig,
    /// Only used by the `replay` command.
    #[serde(default)]
    pub replay: Option<ReplayConfig>,
    /// Price history, past episodes and patterns (off unless enabled).
    #[serde(default)]
    pub knowledge: crate::knowledge::KnowledgeConfig,
    /// Fast breakout strategy (rule-based, real-time crypto prices).
    #[serde(default)]
    pub momentum: at_platform::momentum::MomentumConfig,
    #[serde(default)]
    pub research: crate::research::ResearchConfig,
}

/// A position bought at the start of a replay so that bearish signals have something to act on.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SeedPosition {
    pub symbol: String,
    pub quantity: f64,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReplayConfig {
    pub from: Timestamp,
    pub to: Timestamp,
    #[serde(default = "default_step_secs")]
    pub step_secs: u64,
    /// Bought (paper only) at `from`, before the scenario starts.
    #[serde(default)]
    pub seed: Vec<SeedPosition>,
}

fn default_graph_path() -> String {
    "config/graph".into()
}

fn default_step_secs() -> u64 {
    300
}

impl AppConfig {
    pub fn load(path: &Path) -> anyhow::Result<Self> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("reading config {}", path.display()))?;
        Self::from_toml_str(&text).with_context(|| format!("in config {}", path.display()))
    }

    pub fn from_toml_str(text: &str) -> anyhow::Result<Self> {
        let cfg: AppConfig = toml::from_str(text).context("parsing config")?;
        cfg.validate()?;
        Ok(cfg)
    }

    /// Validate every section and the cross-section invariants.
    pub fn validate(&self) -> anyhow::Result<()> {
        AssetUniverse::from_config(&self.universe).context("[universe]")?;
        self.ingest.validate().context("[ingest]")?;
        self.verify.validate().context("[verify]")?;
        self.reasoning.validate().context("[reasoning]")?;
        self.risk.validate().context("[risk]")?;
        self.execution.validate().context("[execution]")?;
        self.platform.validate().context("[platform]")?;
        self.knowledge.validate().context("[knowledge]")?;
        self.momentum.validate().context("[momentum]")?;
        if self.momentum.enabled {
            let universe = AssetUniverse::from_config(&self.universe)?;
            for m in &self.momentum.symbols {
                let a = universe.get(&m.symbol).with_context(|| {
                    format!("[momentum] symbol {} is not in [universe]", m.symbol)
                })?;
                anyhow::ensure!(
                    a.tradeable,
                    "[momentum] symbol {} is not tradeable",
                    m.symbol
                );
            }
        }
        anyhow::ensure!(
            (self.execution.starting_cash - self.execution.paper.starting_cash).abs() < 1e-9,
            "execution.starting_cash ({}) must equal execution.paper.starting_cash ({}) or reconciliation fails",
            self.execution.starting_cash,
            self.execution.paper.starting_cash
        );
        if let Some(r) = &self.replay {
            anyhow::ensure!(r.from < r.to, "[replay] from must be before to");
            anyhow::ensure!(r.step_secs > 0, "[replay] step_secs must be > 0");
            for s in &r.seed {
                anyhow::ensure!(
                    s.quantity.is_finite() && s.quantity > 0.0,
                    "[replay] seed {}: quantity must be > 0",
                    s.symbol
                );
            }
        }
        Ok(())
    }

    pub fn universe(&self) -> anyhow::Result<AssetUniverse> {
        AssetUniverse::from_config(&self.universe)
    }

    /// The news-to-asset map: one TOML file, or a folder with one file per section.
    pub fn load_graph(&self, universe: &AssetUniverse) -> anyhow::Result<ExposureGraph> {
        Ok(self
            .load_graph_and_knowledge(universe, chrono::Utc::now().date_naive())?
            .0)
    }

    /// The map plus, when `[knowledge]` is enabled, what history taught: pattern rules (weighted
    /// by how often they held) are added to the map, and the episode memory is returned.
    pub fn load_graph_and_knowledge(
        &self,
        universe: &AssetUniverse,
        today: chrono::NaiveDate,
    ) -> anyhow::Result<(ExposureGraph, Option<crate::knowledge::Knowledge>)> {
        let knowledge = if self.knowledge.enabled {
            Some(
                crate::knowledge::build_knowledge(&self.knowledge, &self.platform.data_dir, today)
                    .context("loading episodes and patterns")?,
            )
        } else {
            None
        };
        let extra = knowledge
            .as_ref()
            .map(|k| k.edges.clone())
            .unwrap_or_default();
        let (graph, added) = ExposureGraph::load_with_edges(
            std::path::Path::new(&self.graph_path),
            universe,
            &extra,
        )
        .with_context(|| format!("in exposure graph {}", self.graph_path))?;
        if knowledge.is_some() {
            tracing::info!(
                pattern_rules = added.len(),
                "exposure graph: pattern rules added (weighted by history)"
            );
        }
        if !graph.skipped_symbols().is_empty() {
            tracing::info!(
                symbols = ?graph.skipped_symbols(),
                "exposure graph: assets on the map that this config does not trade were left out"
            );
        }
        Ok((graph, knowledge))
    }
}
