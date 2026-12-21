//! The shipped graph and example config must load against the shared sample world.

use std::collections::BTreeMap;
use std::path::PathBuf;

use at_core::testkit::sample_universe;
use at_reason::{ExposureGraph, Move, NodeKind, Propagation, ReasonConfig, Seed};
use serde::Deserialize;

fn config_path(rel: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../config")
        .join(rel)
}

fn graph() -> ExposureGraph {
    ExposureGraph::load(&config_path("graph"), &sample_universe()).unwrap()
}

fn run(g: &ExposureGraph, node: &str, d: Move, s: f64) -> BTreeMap<String, f64> {
    let seeds = [Seed {
        node_id: node.into(),
        direction: d,
        strength: s,
    }];
    g.propagate(&seeds, 3, 0.6)
        .into_iter()
        .filter(|p| p.impact.abs() >= 0.15)
        .map(|p: Propagation| (p.symbol, p.impact))
        .collect()
}

#[test]
fn shipped_graph_loads_with_expected_size_and_every_asset_reachable() {
    let g = graph();
    assert!((40..=100).contains(&g.node_count()), "{}", g.node_count());
    assert!(g.edge_count() >= 80);
    let sample = sample_universe();
    let covered: Vec<&str> = g
        .nodes()
        .filter(|n| n.kind == NodeKind::Asset)
        .filter_map(|n| n.symbol.as_deref())
        .collect();
    for a in sample.iter() {
        assert!(
            covered.contains(&a.symbol.as_str()),
            "{} missing from graph",
            a.symbol
        );
    }
    // every seed node reaches at least one asset of the live universe (some scenarios are
    // deliberately weak: see README)
    #[derive(Deserialize)]
    struct Live {
        universe: at_core::UniverseConfig,
    }
    let live: Live =
        toml::from_str(&std::fs::read_to_string(config_path("live-paper.toml")).unwrap()).unwrap();
    let g = ExposureGraph::load(
        &config_path("graph"),
        &at_core::AssetUniverse::from_config(&live.universe).unwrap(),
    )
    .unwrap();
    for n in g.seed_nodes() {
        let seeds = [Seed {
            node_id: n.id.clone(),
            direction: Move::Up,
            strength: 1.0,
        }];
        assert!(
            !g.propagate(&seeds, 3, 0.6).is_empty(),
            "seed node {} reaches no asset",
            n.id
        );
    }
}

#[test]
fn quantum_ecdsa_threat_hits_crypto_far_more_than_mining_and_lifts_gold() {
    let g = graph();
    let ecdsa = run(&g, "ecdsa_break_risk", Move::Up, 0.8);
    assert!(
        ecdsa["BTCTRY"] < -0.4 && ecdsa["ETHTRY"] < -0.4,
        "{ecdsa:?}"
    );
    assert!(ecdsa["XAUTRY_G"] > 0.15, "{ecdsa:?}");
    let sha = run(&g, "sha256_mining_risk", Move::Up, 0.8);
    assert!(sha["BTCTRY"] > -0.35, "{sha:?}");
    assert!(
        !sha.contains_key("ETHTRY"),
        "PoS Ethereum must not be exposed to SHA-256 risk: {sha:?}"
    );
    assert!(ecdsa["BTCTRY"].abs() > 2.0 * sha["BTCTRY"].abs());
    // generic quantum progress: ECDSA path dominates the mining path
    let q = run(&g, "quantum_computing_progress", Move::Up, 1.0);
    assert!(q["BTCTRY"] < -0.3 && q["ETHTRY"] < -0.2, "{q:?}");
}

#[test]
fn tcmb_hike_hurts_long_bonds_helps_money_market() {
    let g = graph();
    let hike = run(&g, "policy_rate_tr", Move::Up, 0.9);
    assert!(hike["FUND_LTB"] < -0.5, "{hike:?}");
    assert!(hike["FUND_MM"] > 0.4, "{hike:?}");
    assert!(
        hike["USDTRY"] < 0.0,
        "carry should support the lira: {hike:?}"
    );
    let cut = run(&g, "policy_rate_tr", Move::Down, 0.9);
    assert!(cut["FUND_LTB"] > 0.5 && cut["FUND_MM"] < -0.4, "{cut:?}");
}

#[test]
fn war_lifts_defense_and_gold_hurts_airlines_and_risk_on() {
    let g = graph();
    let war = run(&g, "geopolitical_conflict_risk", Move::Up, 1.0);
    assert!(war["ASELS"] > 0.2, "{war:?}");
    assert!(war["XAUTRY_G"] > 0.2, "{war:?}");
    assert!(war["THYAO"] < -0.2, "{war:?}");
    assert!(war["US100"] < -0.15, "{war:?}");
    let peace = run(&g, "geopolitical_conflict_risk", Move::Down, 1.0);
    assert!(peace["ASELS"] < -0.2 && peace["THYAO"] > 0.2);
}

#[test]
fn datacenter_and_chip_policy_flow_to_energy_and_tech() {
    let g = graph();
    let dc = run(&g, "datacenter_regulation", Move::Up, 1.0);
    assert!(
        dc.is_empty() || dc.values().all(|v| *v < 0.0),
        "restriction must not be bullish: {dc:?}"
    );
    let chips = run(&g, "ai_chip_export_controls", Move::Up, 1.0);
    assert!(
        chips["US100"] < -0.1 || chips.is_empty() || chips.values().all(|v| *v < 0.0),
        "{chips:?}"
    );
    let power = g.propagate(
        &[Seed {
            node_id: "datacenter_power_demand".into(),
            direction: Move::Up,
            strength: 1.0,
        }],
        3,
        0.6,
    );
    assert!(power.iter().any(|p| p.symbol == "TUPRS" && p.impact > 0.0));
}

#[test]
fn sector_policy_nodes_hit_their_sector() {
    let g = graph();
    assert!(run(&g, "bank_sector_regulation", Move::Up, 1.0)["AKBNK"] < -0.4);
    assert!(run(&g, "aviation_regulation", Move::Up, 1.0)["THYAO"] < -0.3);
    assert!(run(&g, "fuel_price_regulation", Move::Up, 1.0)["TUPRS"] < -0.4);
    assert!(run(&g, "defense_spending_policy", Move::Up, 1.0)["ASELS"] > 0.3);
    let oil = run(&g, "oil_price", Move::Up, 1.0);
    assert!(oil["TUPRS"] > 0.2 && oil["THYAO"] < -0.2);
}

#[test]
fn every_edge_has_a_note_and_moderate_weight() {
    let mut src = String::new();
    for f in std::fs::read_dir(config_path("graph")).unwrap() {
        let text = std::fs::read_to_string(f.unwrap().path()).unwrap();
        // Keep only the edges of each file (sections have their own top-level keys).
        if let Some(i) = text.find("[[edges]]") {
            src.push_str(&text[i..]);
            src.push('\n');
        }
    }
    #[derive(Deserialize)]
    struct E {
        weight: f64,
        note: String,
    }
    #[derive(Deserialize)]
    struct G {
        edges: Vec<E>,
    }
    let g: G = toml::from_str(&src).unwrap();
    for e in &g.edges {
        assert!(!e.note.is_empty());
        assert!(e.weight <= 0.8, "weights stay moderate: {}", e.weight);
    }
    assert!(
        g.edges
            .iter()
            .filter(|e| e.note.contains("Uncertain"))
            .count()
            >= 10
    );
}

#[test]
fn example_config_parses_and_validates() {
    #[derive(Deserialize)]
    struct Wrapper {
        reasoning: ReasonConfig,
    }
    let src = std::fs::read_to_string(config_path("examples/reasoning.toml")).unwrap();
    let w: Wrapper = toml::from_str(&src).unwrap();
    w.reasoning.validate().unwrap();
    assert_eq!(
        w.reasoning,
        ReasonConfig::default(),
        "example documents the defaults"
    );
}

/// The shipped map is split into sections, and the live config's assets are all on it.
#[test]
fn shipped_map_has_sections_and_covers_every_live_asset() {
    let g = graph();
    assert_eq!(
        g.categories(),
        [
            "Macro & markets (core)",
            "Technology & AI",
            "Energy & oil",
            "Banks & finance",
            "Defense, industry & consumer",
            "Crypto",
            "Gold"
        ]
    );
    #[derive(Deserialize)]
    struct Live {
        universe: at_core::UniverseConfig,
    }
    let live: Live =
        toml::from_str(&std::fs::read_to_string(config_path("live-paper.toml")).unwrap()).unwrap();
    let universe = at_core::AssetUniverse::from_config(&live.universe).unwrap();
    let full = ExposureGraph::load(&config_path("graph"), &universe).unwrap();
    // Only the placeholder TEFAS funds (no live price) are left out of the live map.
    assert!(
        full.skipped_symbols()
            .iter()
            .all(|s| s == "FUND_LTB" || s == "FUND_MM"),
        "{:?}",
        full.skipped_symbols()
    );
    for a in universe.iter() {
        assert!(
            full.nodes()
                .any(|n| n.symbol.as_deref() == Some(a.symbol.as_str())),
            "{} has no node on the map",
            a.symbol
        );
    }
}

/// Spot checks of the new sector links, on the live universe.
#[test]
fn new_sector_links_point_the_right_way() {
    #[derive(Deserialize)]
    struct Live {
        universe: at_core::UniverseConfig,
    }
    let live: Live =
        toml::from_str(&std::fs::read_to_string(config_path("live-paper.toml")).unwrap()).unwrap();
    let universe = at_core::AssetUniverse::from_config(&live.universe).unwrap();
    let g = ExposureGraph::load(&config_path("graph"), &universe).unwrap();
    let ai = run(&g, "hyperscaler_capex", Move::Up, 1.0);
    assert!(ai["NVDA"] > 0.3 && ai["SMH"] > 0.2, "{ai:?}");
    let curbs = run(&g, "ai_chip_export_controls", Move::Up, 1.0);
    assert!(curbs["NVDA"] < -0.3 && curbs["SMH"] < -0.2);
    let oil = run(&g, "opec_supply_policy", Move::Up, 1.0);
    assert!(
        oil["XLE"] > 0.2 && oil["PGSUS"] < 0.0 && oil["THYAO"] < 0.0,
        "{oil:?}"
    );
    let hike = run(&g, "policy_rate_tr", Move::Up, 1.0);
    for bank in ["AKBNK", "GARAN", "YKBNK", "ISCTR"] {
        assert!(hike[bank] < 0.0, "{bank}: {hike:?}");
    }
    let steel = run(&g, "global_recession_risk", Move::Up, 1.0);
    assert!(steel["EREGL"] < 0.0 && steel["FROTO"] < 0.0 && steel["XLF"] < 0.0);
    let war = run(&g, "defense_demand", Move::Up, 1.0);
    assert!(war["ASELS"] > 0.3 && war["ITA"] > 0.3);
    let hack = run(&g, "crypto_security_incident", Move::Up, 1.0);
    for coin in ["SOLTRY", "XRPTRY", "AVAXTRY", "FETTRY"] {
        assert!(hack[coin] < 0.0, "{coin}");
    }
}
