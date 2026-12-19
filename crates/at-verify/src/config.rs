//! Configuration for the verification layer (`[verify]` section).

use std::collections::BTreeSet;

use anyhow::{bail, ensure};
use serde::{Deserialize, Serialize};

use crate::lexicon::{default_concepts, Concept};

/// How a source is classified. Only `official` and `primary_agency` sources may confirm.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Tier {
    /// Central banks, regulators, exchanges, ministries.
    Official,
    /// Primary news agencies.
    PrimaryAgency,
    /// Other news outlets.
    Secondary,
    /// Social accounts and channels.
    Social,
    /// Research feeds (arXiv, advisories).
    Research,
}

/// One entry of the source registry (`[[verify.sources]]`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SourceEntry {
    /// Source id, matched exactly or as the part before `:` of an item's `source_id`.
    pub id: String,
    /// Prior credibility in `[0, 1]`.
    pub credibility: f64,
    /// Tier of the source.
    pub tier: Tier,
    /// Sources republishing the same wire share a group and count once for independence.
    #[serde(default)]
    pub syndication_group: Option<String>,
    /// May this source confirm or deny an event? Requires an official or primary-agency tier.
    #[serde(default)]
    pub can_confirm: bool,
}

/// Default credibility per `SourceKind` for sources absent from the registry.
/// Unregistered sources can never confirm, whatever their kind.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct KindDefaults {
    /// `SourceKind::Official`.
    pub official: f64,
    /// `SourceKind::NewsWire`.
    pub news_wire: f64,
    /// `SourceKind::News`.
    pub news: f64,
    /// `SourceKind::Research`.
    pub research: f64,
    /// `SourceKind::Geopolitical`.
    pub geopolitical: f64,
    /// `SourceKind::Social`.
    pub social: f64,
}

impl Default for KindDefaults {
    fn default() -> Self {
        KindDefaults {
            official: 0.95,
            news_wire: 0.85,
            news: 0.6,
            research: 0.7,
            geopolitical: 0.6,
            social: 0.3,
        }
    }
}

/// Verification layer configuration.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct VerifyConfig {
    /// Events with no activity for this long leave the active set.
    pub window_hours: u32,
    /// Minimum cosine similarity to attach an item to an existing event.
    pub similarity_threshold: f64,
    /// Lower threshold used for items carrying a denial cue (the cue words are stripped before
    /// embedding, so a denial is matched on the claim it denies).
    pub denial_similarity_threshold: f64,
    /// A repeat from the same source at or above this similarity is dropped.
    pub repeat_similarity: f64,
    /// Minimum current weight of a `can_confirm` source to confirm an event.
    pub confirm_min_weight: f64,
    /// Minimum combined credibility (with at least two independent groups) for `Developing`.
    pub developing_min_credibility: f64,
    /// Beta prior strength `k`: `alpha = cred * k`, `beta = (1 - cred) * k`.
    pub prior_strength: f64,
    /// Denial cues. Folded at load; a trailing `*` on a word makes it a prefix match.
    pub denial_cues: Vec<String>,
    /// Hard cap on simultaneously active events (oldest activity evicted first).
    pub max_active_events: usize,
    /// How long compact records of expired events are kept for `record_outcome`.
    pub archive_days: u32,
    /// Source registry.
    pub sources: Vec<SourceEntry>,
    /// Per-kind default credibility for unregistered sources.
    pub kind_defaults: KindDefaults,
    /// Bilingual concept lexicon used by the embedder.
    pub concepts: Vec<Concept>,
}

impl Default for VerifyConfig {
    fn default() -> Self {
        VerifyConfig {
            window_hours: 72,
            similarity_threshold: 0.25,
            denial_similarity_threshold: 0.25,
            repeat_similarity: 0.95,
            confirm_min_weight: 0.85,
            developing_min_credibility: 0.6,
            prior_strength: 20.0,
            denial_cues: default_denial_cues(),
            max_active_events: 5_000,
            archive_days: 30,
            sources: Vec::new(),
            kind_defaults: KindDefaults::default(),
            concepts: default_concepts(),
        }
    }
}

/// Built-in Turkish and English denial cues.
pub fn default_denial_cues() -> Vec<String> {
    [
        "yalanla*",
        "asilsiz",
        "dogru degil",
        "iddialari reddetti",
        "iddiayi reddetti",
        "denied",
        "denies",
        "deny",
        "no plans to",
        "not true",
        "false report",
        "fake",
        "refuted",
        "baseless",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect()
}

fn unit(name: &str, v: f64) -> anyhow::Result<()> {
    ensure!(
        v.is_finite() && (0.0..=1.0).contains(&v),
        "verify.{name} must be within [0, 1], got {v}"
    );
    Ok(())
}

impl VerifyConfig {
    /// Parse the contents of the `[verify]` table (or a document containing it).
    pub fn from_toml_str(s: &str) -> anyhow::Result<VerifyConfig> {
        #[derive(Deserialize)]
        struct Doc {
            verify: VerifyConfig,
        }
        let doc: Doc = toml::from_str(s)?;
        doc.verify.validate()?;
        Ok(doc.verify)
    }

    /// Check ranges and registry consistency.
    pub fn validate(&self) -> anyhow::Result<()> {
        ensure!(self.window_hours > 0, "verify.window_hours must be > 0");
        ensure!(self.archive_days > 0, "verify.archive_days must be > 0");
        ensure!(
            self.max_active_events > 0,
            "verify.max_active_events must be > 0"
        );
        ensure!(
            self.similarity_threshold > 0.0 && self.similarity_threshold <= 1.0,
            "verify.similarity_threshold must be in (0, 1]"
        );
        ensure!(
            self.denial_similarity_threshold > 0.0
                && self.denial_similarity_threshold <= self.similarity_threshold,
            "verify.denial_similarity_threshold must be in (0, similarity_threshold]"
        );
        ensure!(
            self.repeat_similarity > 0.0 && self.repeat_similarity <= 1.0,
            "verify.repeat_similarity must be in (0, 1]"
        );
        unit("confirm_min_weight", self.confirm_min_weight)?;
        unit(
            "developing_min_credibility",
            self.developing_min_credibility,
        )?;
        ensure!(
            self.prior_strength.is_finite() && self.prior_strength > 0.0,
            "verify.prior_strength must be > 0"
        );
        let k = &self.kind_defaults;
        for (n, v) in [
            ("kind_defaults.official", k.official),
            ("kind_defaults.news_wire", k.news_wire),
            ("kind_defaults.news", k.news),
            ("kind_defaults.research", k.research),
            ("kind_defaults.geopolitical", k.geopolitical),
            ("kind_defaults.social", k.social),
        ] {
            unit(n, v)?;
        }
        let mut seen = BTreeSet::new();
        for s in &self.sources {
            ensure!(!s.id.trim().is_empty(), "verify.sources: empty id");
            if !seen.insert(s.id.as_str()) {
                bail!("verify.sources: duplicate id '{}'", s.id);
            }
            unit(&format!("sources['{}'].credibility", s.id), s.credibility)?;
            if s.can_confirm && !matches!(s.tier, Tier::Official | Tier::PrimaryAgency) {
                bail!(
                    "verify.sources['{}']: can_confirm requires tier official or primary_agency",
                    s.id
                );
            }
            if let Some(g) = &s.syndication_group {
                ensure!(
                    !g.trim().is_empty(),
                    "verify.sources['{}']: empty syndication_group",
                    s.id
                );
            }
        }
        for c in &self.concepts {
            ensure!(!c.name.trim().is_empty(), "verify.concepts: empty name");
            ensure!(
                !c.terms.is_empty(),
                "verify.concepts['{}']: no terms",
                c.name
            );
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_is_valid() {
        VerifyConfig::default().validate().unwrap();
    }

    #[test]
    fn rejects_bad_values() {
        let d = VerifyConfig::default;
        assert!(VerifyConfig {
            similarity_threshold: 0.0,
            ..d()
        }
        .validate()
        .is_err());
        assert!(VerifyConfig {
            denial_similarity_threshold: 0.9,
            ..d()
        }
        .validate()
        .is_err());
        assert!(VerifyConfig {
            confirm_min_weight: f64::NAN,
            ..d()
        }
        .validate()
        .is_err());
        assert!(VerifyConfig {
            window_hours: 0,
            ..d()
        }
        .validate()
        .is_err());
    }

    #[test]
    fn rejects_inconsistent_registry() {
        let entry = |id: &str, tier, can_confirm| SourceEntry {
            id: id.into(),
            credibility: 0.5,
            tier,
            syndication_group: None,
            can_confirm,
        };
        let with = |sources| VerifyConfig {
            sources,
            ..VerifyConfig::default()
        };
        let dup = with(vec![
            entry("a", Tier::Official, true),
            entry("a", Tier::Official, false),
        ]);
        assert!(dup
            .validate()
            .unwrap_err()
            .to_string()
            .contains("duplicate"));
        assert!(with(vec![entry("x", Tier::Social, true)])
            .validate()
            .is_err());
        let bad = SourceEntry {
            credibility: 1.5,
            ..entry("y", Tier::Secondary, false)
        };
        assert!(with(vec![bad]).validate().is_err());
    }

    #[test]
    fn partial_toml_uses_defaults() {
        let c = VerifyConfig::from_toml_str("[verify]\nwindow_hours = 6\n").unwrap();
        assert_eq!(c.window_hours, 6);
        assert_eq!(
            c.similarity_threshold,
            VerifyConfig::default().similarity_threshold
        );
        assert!(!c.denial_cues.is_empty());
    }

    #[test]
    fn shipped_example_parses_and_validates() {
        let text = include_str!("../../../config/examples/verify.toml");
        let c = VerifyConfig::from_toml_str(text).unwrap();
        assert!(!c.sources.is_empty());
        assert!(c.sources.iter().any(|s| s.can_confirm));
    }
}
