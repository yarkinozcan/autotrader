//! Configuration for the reasoning layer (`[reasoning]` in the app config).

use serde::{Deserialize, Serialize};

/// Which LLM backend serves the council.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LlmProvider {
    /// Anthropic Messages API with forced tool-use structured output.
    Anthropic,
    /// Deterministic keyword rules. Offline, no API key, used for replays and tests.
    #[default]
    RuleBased,
    /// A local model served by Ollama (no API key, no per-call cost).
    Ollama,
}

/// LLM backend settings (`[reasoning.llm]`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LlmConfig {
    /// Backend. Defaults to `rule_based` so a fresh install never calls out by accident.
    pub provider: LlmProvider,
    /// Model for the cheap triage stage.
    pub fast_model: String,
    /// Model for specialists and the devil's advocate.
    pub deep_model: String,
    /// Name of the environment variable holding the API key. The key itself is never configured.
    pub api_key_env: String,
    /// API base URL (override for proxies or tests).
    pub base_url: String,
    /// Value of the `anthropic-version` header.
    pub anthropic_version: String,
    /// Output token cap for fast-tier calls.
    pub max_tokens_fast: u32,
    /// Output token cap for deep-tier calls.
    pub max_tokens_deep: u32,
    /// Budget: maximum LLM calls in any rolling hour. Over budget the engine skips events (fail closed).
    pub max_calls_per_hour: u32,
    /// Ollama server URL (provider = "ollama").
    pub ollama_url: String,
    /// Ollama model for both tiers, e.g. "qwen3:14b" (provider = "ollama").
    pub ollama_model: String,
    /// Seconds to wait for one local-model answer; local generation is slower than an API.
    pub ollama_timeout_secs: u64,
}

impl Default for LlmConfig {
    fn default() -> Self {
        LlmConfig {
            provider: LlmProvider::RuleBased,
            fast_model: "claude-haiku-5-5".into(),
            deep_model: "claude-sonnet-5-5".into(),
            api_key_env: "ANTHROPIC_API_KEY".into(),
            base_url: "https://api.anthropic.com".into(),
            anthropic_version: "2023-06-01".into(),
            max_tokens_fast: 1024,
            max_tokens_deep: 2048,
            max_calls_per_hour: 120,
            ollama_url: "http://127.0.0.1:11434".into(),
            ollama_model: "qwen3:14b".into(),
            ollama_timeout_secs: 180,
        }
    }
}

/// Reasoning engine settings.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ReasonConfig {
    /// Maximum number of edges in a propagation path.
    pub max_depth: usize,
    /// Per extra hop attenuation of a path's impact, in (0, 1].
    pub decay: f64,
    /// Minimum |graph impact| for an asset to become a candidate.
    pub min_impact: f64,
    /// Maximum candidate assets per event.
    pub max_candidates: usize,
    /// Minimum final confidence for emitting a signal.
    pub min_confidence: f64,
    /// A `Corroborated` update is re-analysed only if credibility rose by at least this much.
    pub reanalysis_credibility_delta: f64,
    /// Daily volatility used when there are not enough bars to estimate it.
    pub default_daily_vol: f64,
    /// Lookback (days) for the volatility estimate.
    pub vol_lookback_days: u32,
    /// Per-field cap on source characters shown to a model.
    pub max_source_chars: usize,
    /// How long (hours) per-event analysis memory is kept.
    pub memo_retention_hours: u32,
    /// LLM backend.
    pub llm: LlmConfig,
    /// Continuous map learning from what news predicted vs. how prices moved.
    pub learning: crate::learning::LearningConfig,
}

impl Default for ReasonConfig {
    fn default() -> Self {
        ReasonConfig {
            max_depth: 3,
            decay: 0.6,
            min_impact: 0.15,
            max_candidates: 6,
            min_confidence: 0.35,
            reanalysis_credibility_delta: 0.15,
            default_daily_vol: 0.02,
            vol_lookback_days: 30,
            max_source_chars: 4000,
            memo_retention_hours: 168,
            llm: LlmConfig::default(),
            learning: crate::learning::LearningConfig::default(),
        }
    }
}

impl ReasonConfig {
    /// Reject values that would make the engine misbehave. Call once at start-up.
    pub fn validate(&self) -> anyhow::Result<()> {
        let unit = |name: &str, v: f64, lo_open: bool| -> anyhow::Result<()> {
            let lo_ok = if lo_open { v > 0.0 } else { v >= 0.0 };
            if !v.is_finite() || !lo_ok || v > 1.0 {
                anyhow::bail!(
                    "reasoning.{name} must be within {}0, 1], got {v}",
                    if lo_open { "(" } else { "[" }
                );
            }
            Ok(())
        };
        self.learning.validate()?;
        if !(1..=5).contains(&self.max_depth) {
            anyhow::bail!("reasoning.max_depth must be 1..=5, got {}", self.max_depth);
        }
        unit("decay", self.decay, true)?;
        unit("min_impact", self.min_impact, false)?;
        unit("min_confidence", self.min_confidence, false)?;
        if self.max_candidates == 0 || self.max_candidates > 20 {
            anyhow::bail!(
                "reasoning.max_candidates must be 1..=20, got {}",
                self.max_candidates
            );
        }
        if !self.reanalysis_credibility_delta.is_finite() || self.reanalysis_credibility_delta < 0.0
        {
            anyhow::bail!("reasoning.reanalysis_credibility_delta must be >= 0");
        }
        if !self.default_daily_vol.is_finite() || self.default_daily_vol <= 0.0 {
            anyhow::bail!("reasoning.default_daily_vol must be > 0");
        }
        if self.vol_lookback_days < 5 {
            anyhow::bail!("reasoning.vol_lookback_days must be >= 5");
        }
        if self.max_source_chars < 200 {
            anyhow::bail!("reasoning.max_source_chars must be >= 200");
        }
        if self.llm.provider == LlmProvider::Anthropic {
            if self.llm.fast_model.trim().is_empty() || self.llm.deep_model.trim().is_empty() {
                anyhow::bail!("reasoning.llm models must not be empty");
            }
            if self.llm.api_key_env.trim().is_empty() {
                anyhow::bail!("reasoning.llm.api_key_env must not be empty");
            }
        }
        if self.llm.provider == LlmProvider::Ollama {
            if self.llm.ollama_model.trim().is_empty() {
                anyhow::bail!("reasoning.llm.ollama_model must not be empty");
            }
            if !(self.llm.ollama_url.starts_with("http://")
                || self.llm.ollama_url.starts_with("https://"))
            {
                anyhow::bail!("reasoning.llm.ollama_url must start with http:// or https://");
            }
            if !(10..=900).contains(&self.llm.ollama_timeout_secs) {
                anyhow::bail!("reasoning.llm.ollama_timeout_secs must be 10..=900");
            }
        }
        if self.llm.max_tokens_fast < 256 || self.llm.max_tokens_deep < 256 {
            anyhow::bail!("reasoning.llm max_tokens must be >= 256");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_is_valid_and_offline() {
        let c = ReasonConfig::default();
        c.validate().unwrap();
        assert_eq!(c.llm.provider, LlmProvider::RuleBased);
    }

    #[test]
    fn partial_toml_uses_defaults() {
        let c: ReasonConfig =
            toml::from_str("min_confidence = 0.5\n[llm]\nprovider = \"anthropic\"").unwrap();
        assert_eq!(c.min_confidence, 0.5);
        assert_eq!(c.llm.provider, LlmProvider::Anthropic);
        assert_eq!(c.llm.fast_model, "claude-haiku-5-5");
        assert_eq!(c.max_candidates, 6);
    }

    #[test]
    fn rejects_bad_values() {
        for mutate in [
            (|c: &mut ReasonConfig| c.decay = 0.0) as fn(&mut ReasonConfig),
            |c| c.decay = 1.5,
            |c| c.max_depth = 0,
            |c| c.min_confidence = f64::NAN,
            |c| c.max_candidates = 0,
            |c| c.default_daily_vol = 0.0,
            |c| c.llm.max_tokens_deep = 10,
        ] {
            let mut c = ReasonConfig::default();
            mutate(&mut c);
            assert!(c.validate().is_err());
        }
    }
}
