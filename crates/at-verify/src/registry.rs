//! Source registry: maps an item's `source_id` to credibility prior, tier, syndication group
//! and confirmation rights.

use std::collections::BTreeMap;

use at_core::SourceKind;

use crate::config::{KindDefaults, SourceEntry, Tier, VerifyConfig};

/// What the registry knows about the source of one item.
#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedSource {
    /// Prior credibility (registry entry or per-kind default).
    pub prior: f64,
    /// Tier (derived from the kind for unregistered sources).
    pub tier: Tier,
    /// Independence key: items whose sources share this key count once. It is the
    /// syndication group when configured, otherwise the source *family* (the registry id, or the
    /// part of the item id before `:`), so many accounts under one social feed count once.
    pub group: String,
    /// May confirm or deny events. Always false for unregistered sources.
    pub can_confirm: bool,
    /// Whether the id matched a registry entry.
    pub registered: bool,
}

/// Lookup table built from `[[verify.sources]]`.
#[derive(Debug, Clone)]
pub struct SourceRegistry {
    entries: BTreeMap<String, SourceEntry>,
    defaults: KindDefaults,
}

impl SourceRegistry {
    /// Build from a (validated) config.
    pub fn new(cfg: &VerifyConfig) -> SourceRegistry {
        SourceRegistry {
            entries: cfg
                .sources
                .iter()
                .map(|s| (s.id.clone(), s.clone()))
                .collect(),
            defaults: cfg.kind_defaults,
        }
    }

    /// Resolve `source_id`: exact registry id, then the prefix before the first `:`, then the
    /// per-kind default.
    pub fn resolve(&self, source_id: &str, kind: SourceKind) -> ResolvedSource {
        let family = source_id.split_once(':').map_or(source_id, |(p, _)| p);
        let hit = self
            .entries
            .get(source_id)
            .or_else(|| self.entries.get(family));
        match hit {
            Some(e) => ResolvedSource {
                prior: e.credibility,
                tier: e.tier,
                group: match &e.syndication_group {
                    Some(g) => format!("group:{g}"),
                    None => format!("source:{}", e.id),
                },
                can_confirm: e.can_confirm,
                registered: true,
            },
            None => ResolvedSource {
                prior: self.default_for(kind),
                tier: tier_for(kind),
                group: format!("source:{family}"),
                can_confirm: false,
                registered: false,
            },
        }
    }

    fn default_for(&self, kind: SourceKind) -> f64 {
        let d = &self.defaults;
        match kind {
            SourceKind::Official => d.official,
            SourceKind::NewsWire => d.news_wire,
            SourceKind::News => d.news,
            SourceKind::Research => d.research,
            SourceKind::Geopolitical => d.geopolitical,
            SourceKind::Social => d.social,
        }
    }
}

fn tier_for(kind: SourceKind) -> Tier {
    match kind {
        SourceKind::Official => Tier::Official,
        SourceKind::NewsWire => Tier::PrimaryAgency,
        SourceKind::News | SourceKind::Geopolitical => Tier::Secondary,
        SourceKind::Research => Tier::Research,
        SourceKind::Social => Tier::Social,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn registry() -> SourceRegistry {
        let cfg = VerifyConfig {
            sources: vec![
                SourceEntry {
                    id: "tcmb_press".into(),
                    credibility: 0.99,
                    tier: Tier::Official,
                    syndication_group: None,
                    can_confirm: true,
                },
                SourceEntry {
                    id: "x_macro".into(),
                    credibility: 0.4,
                    tier: Tier::Social,
                    syndication_group: None,
                    can_confirm: false,
                },
                SourceEntry {
                    id: "reuters".into(),
                    credibility: 0.9,
                    tier: Tier::PrimaryAgency,
                    syndication_group: Some("wire_r".into()),
                    can_confirm: true,
                },
                SourceEntry {
                    id: "reuters_tr".into(),
                    credibility: 0.85,
                    tier: Tier::Secondary,
                    syndication_group: Some("wire_r".into()),
                    can_confirm: false,
                },
            ],
            ..VerifyConfig::default()
        };
        SourceRegistry::new(&cfg)
    }

    #[test]
    fn exact_then_prefix_then_kind_default() {
        let r = registry();
        let exact = r.resolve("tcmb_press", SourceKind::Official);
        assert!(exact.registered && exact.can_confirm);
        assert_eq!(exact.prior, 0.99);

        let prefix = r.resolve("x_macro:someone", SourceKind::Social);
        assert!(prefix.registered);
        assert_eq!(prefix.prior, 0.4);
        assert_eq!(
            prefix.group,
            r.resolve("x_macro:other", SourceKind::Social).group
        );

        let unknown = r.resolve("mystery_blog", SourceKind::News);
        assert!(!unknown.registered);
        assert_eq!(unknown.prior, 0.6);
    }

    #[test]
    fn unknown_sources_never_confirm_even_if_official_kind() {
        let r = registry();
        let u = r.resolve("some_ministry", SourceKind::Official);
        assert_eq!(u.prior, 0.95);
        assert!(!u.can_confirm);
    }

    #[test]
    fn kind_defaults_match_spec() {
        let r = registry();
        let p = |k| r.resolve("nope", k).prior;
        assert_eq!(p(SourceKind::Official), 0.95);
        assert_eq!(p(SourceKind::NewsWire), 0.85);
        assert_eq!(p(SourceKind::News), 0.6);
        assert_eq!(p(SourceKind::Research), 0.7);
        assert_eq!(p(SourceKind::Geopolitical), 0.6);
        assert_eq!(p(SourceKind::Social), 0.3);
    }

    #[test]
    fn syndication_group_is_shared() {
        let r = registry();
        assert_eq!(
            r.resolve("reuters", SourceKind::NewsWire).group,
            r.resolve("reuters_tr", SourceKind::News).group
        );
        assert_ne!(
            r.resolve("reuters", SourceKind::NewsWire).group,
            r.resolve("tcmb_press", SourceKind::Official).group
        );
    }

    #[test]
    fn unknown_accounts_of_one_family_share_a_group() {
        let r = registry();
        assert_eq!(
            r.resolve("tg:chan_a", SourceKind::Social).group,
            r.resolve("tg:chan_b", SourceKind::Social).group
        );
    }
}
