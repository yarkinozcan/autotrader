//! Exposure graph: a hand-curated causal map from events (factors, technologies, macro
//! variables) to tradeable assets, and path-based impact propagation over it.
//!
//! The graph is the *closed vocabulary* of the reasoning layer: models may only seed existing
//! non-asset nodes, and only assets reachable through the graph can ever become signals.

use std::collections::{BTreeMap, BTreeSet};

use at_core::{AssetUniverse, Direction};
use regex::Regex;
use serde::{Deserialize, Serialize};

/// Kind of a graph node.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NodeKind {
    /// Abstract driver, e.g. global risk appetite.
    Factor,
    /// Technology development, e.g. quantum computing progress.
    Technology,
    /// Macro variable, e.g. a policy rate.
    Macro,
    /// Sector or regulatory regime.
    Sector,
    /// Geographic theatre.
    Region,
    /// Leaf node standing for a tradeable asset (carries `symbol`).
    Asset,
}

/// A node of the exposure graph.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Node {
    /// Unique snake_case id.
    pub id: String,
    /// Node kind.
    pub kind: NodeKind,
    /// Short human label.
    pub label: String,
    /// What "up" and "down" mean for this node. Shown to the triage model.
    #[serde(default)]
    pub description: String,
    /// Universe symbol; required for (and only for) asset nodes.
    #[serde(default)]
    pub symbol: Option<String>,
}

/// A directed causal edge: when `from` moves up, `to` moves in direction `sign`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Edge {
    /// Source node id.
    pub from: String,
    /// Target node id.
    pub to: String,
    /// +1 (same direction) or -1 (opposite).
    pub sign: i8,
    /// Transmission strength in (0, 1].
    pub weight: f64,
    /// Rationale and caveats (mark uncertain edges).
    #[serde(default)]
    pub note: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawGraph {
    nodes: Vec<Node>,
    edges: Vec<Edge>,
}

/// Direction a seed node is moving.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Move {
    /// The quantity described by the node rises.
    Up,
    /// The quantity described by the node falls.
    Down,
}

impl Move {
    /// +1 for `Up`, -1 for `Down`.
    pub fn sign(self) -> f64 {
        match self {
            Move::Up => 1.0,
            Move::Down => -1.0,
        }
    }

    /// Lower-case name as used in prompts and traces.
    pub fn as_str(self) -> &'static str {
        match self {
            Move::Up => "up",
            Move::Down => "down",
        }
    }
}

/// A starting point for propagation.
#[derive(Debug, Clone, PartialEq)]
pub struct Seed {
    /// Graph node id (non-asset).
    pub node_id: String,
    /// Direction of the move.
    pub direction: Move,
    /// Strength in [0, 1].
    pub strength: f64,
}

/// Aggregated impact on one asset.
#[derive(Debug, Clone, PartialEq)]
pub struct Propagation {
    /// Universe symbol.
    pub symbol: String,
    /// Signed impact (sum over paths), clamped to [-1, 1]. Positive = bullish.
    pub impact: f64,
    /// Up to three strongest paths, rendered for the reasoning trace.
    pub paths: Vec<String>,
}

impl Propagation {
    /// Direction implied by the sign of the impact (zero counts as bullish only if positive).
    pub fn direction(&self) -> Direction {
        if self.impact >= 0.0 {
            Direction::Bullish
        } else {
            Direction::Bearish
        }
    }
}

struct PathHit {
    contribution: f64,
    text: String,
}

/// The validated exposure graph.
#[derive(Debug, Clone)]
pub struct ExposureGraph {
    nodes: BTreeMap<String, Node>,
    out: BTreeMap<String, Vec<Edge>>,
    edge_count: usize,
}

impl ExposureGraph {
    /// Parse and validate a graph from TOML (`[[nodes]]` and `[[edges]]`) against the universe.
    ///
    /// Validation: unique snake_case node ids; asset nodes carry a symbol that exists in the
    /// universe and is unique; other nodes carry no symbol; edges reference existing nodes, have
    /// sign ±1 and weight in (0, 1], no self-loops or duplicates, and never leave an asset node.
    pub fn from_toml_str(src: &str, universe: &AssetUniverse) -> anyhow::Result<Self> {
        let raw: RawGraph =
            toml::from_str(src).map_err(|e| anyhow::anyhow!("graph parse error: {e}"))?;
        let id_re = Regex::new(r"^[a-z][a-z0-9_]{0,63}$")?;
        let mut nodes = BTreeMap::new();
        let mut symbols = BTreeSet::new();
        for n in raw.nodes {
            if !id_re.is_match(&n.id) {
                anyhow::bail!(
                    "graph: invalid node id {:?} (snake_case, <= 64 chars)",
                    n.id
                );
            }
            match (n.kind, &n.symbol) {
                (NodeKind::Asset, Some(sym)) => {
                    if !universe.contains(sym) {
                        anyhow::bail!("graph: asset node {} references unknown symbol {sym}", n.id);
                    }
                    if !symbols.insert(sym.clone()) {
                        anyhow::bail!("graph: symbol {sym} used by more than one asset node");
                    }
                }
                (NodeKind::Asset, None) => {
                    anyhow::bail!("graph: asset node {} has no symbol", n.id)
                }
                (_, Some(_)) => {
                    anyhow::bail!("graph: non-asset node {} must not carry a symbol", n.id)
                }
                (_, None) => {}
            }
            if nodes.insert(n.id.clone(), n.clone()).is_some() {
                anyhow::bail!("graph: duplicate node id {}", n.id);
            }
        }
        let mut out: BTreeMap<String, Vec<Edge>> = BTreeMap::new();
        let mut seen = BTreeSet::new();
        let mut edge_count = 0;
        for e in raw.edges {
            let from = match (nodes.get(&e.from), nodes.get(&e.to)) {
                (Some(f), Some(_)) => f,
                _ => anyhow::bail!(
                    "graph: edge {} -> {} references an unknown node",
                    e.from,
                    e.to
                ),
            };
            if from.kind == NodeKind::Asset {
                anyhow::bail!("graph: edge {} -> {} leaves an asset node", e.from, e.to);
            }
            if e.from == e.to {
                anyhow::bail!("graph: self-loop on {}", e.from);
            }
            if e.sign != 1 && e.sign != -1 {
                anyhow::bail!(
                    "graph: edge {} -> {} has sign {} (must be 1 or -1)",
                    e.from,
                    e.to,
                    e.sign
                );
            }
            if !e.weight.is_finite() || e.weight <= 0.0 || e.weight > 1.0 {
                anyhow::bail!(
                    "graph: edge {} -> {} weight {} outside (0, 1]",
                    e.from,
                    e.to,
                    e.weight
                );
            }
            if !seen.insert((e.from.clone(), e.to.clone())) {
                anyhow::bail!("graph: duplicate edge {} -> {}", e.from, e.to);
            }
            out.entry(e.from.clone()).or_default().push(e);
            edge_count += 1;
        }
        Ok(ExposureGraph {
            nodes,
            out,
            edge_count,
        })
    }

    /// Number of nodes.
    pub fn node_count(&self) -> usize {
        self.nodes.len()
    }

    /// Number of edges.
    pub fn edge_count(&self) -> usize {
        self.edge_count
    }

    /// Node by id.
    pub fn node(&self, id: &str) -> Option<&Node> {
        self.nodes.get(id)
    }

    /// All nodes, sorted by id.
    pub fn nodes(&self) -> impl Iterator<Item = &Node> {
        self.nodes.values()
    }

    /// Nodes a model may seed (every non-asset node), sorted by id.
    pub fn seed_nodes(&self) -> impl Iterator<Item = &Node> {
        self.nodes.values().filter(|n| n.kind != NodeKind::Asset)
    }

    /// Enumerate simple paths (no repeated node) of at most `max_depth` edges from each seed to
    /// asset nodes. A path contributes `strength * dir * prod(sign*weight) * decay^(hops-1)`;
    /// contributions are summed per asset and clamped to [-1, 1]. Unknown or asset seeds and
    /// non-finite strengths are ignored. Result is sorted by |impact| descending, then symbol.
    pub fn propagate(&self, seeds: &[Seed], max_depth: usize, decay: f64) -> Vec<Propagation> {
        let mut hits: BTreeMap<String, Vec<PathHit>> = BTreeMap::new();
        for seed in seeds {
            let Some(node) = self.nodes.get(&seed.node_id) else {
                continue;
            };
            if node.kind == NodeKind::Asset || !seed.strength.is_finite() {
                continue;
            }
            let strength = seed.strength.clamp(0.0, 1.0);
            let label = format!("{}[{} {:.2}]", node.id, seed.direction.as_str(), strength);
            let mut on_path = vec![node.id.as_str()];
            self.walk(
                &node.id,
                &mut on_path,
                &label,
                strength * seed.direction.sign(),
                1,
                max_depth,
                decay,
                &mut hits,
            );
        }
        let mut result: Vec<Propagation> = hits
            .into_iter()
            .map(|(symbol, mut h)| {
                let total: f64 = h.iter().map(|x| x.contribution).sum();
                h.sort_by(|a, b| {
                    b.contribution
                        .abs()
                        .total_cmp(&a.contribution.abs())
                        .then_with(|| a.text.cmp(&b.text))
                });
                Propagation {
                    symbol,
                    impact: total.clamp(-1.0, 1.0),
                    paths: h.into_iter().take(3).map(|x| x.text).collect(),
                }
            })
            .collect();
        result.sort_by(|a, b| {
            b.impact
                .abs()
                .total_cmp(&a.impact.abs())
                .then_with(|| a.symbol.cmp(&b.symbol))
        });
        result
    }

    #[allow(clippy::too_many_arguments)]
    fn walk<'a>(
        &'a self,
        node: &str,
        on_path: &mut Vec<&'a str>,
        text: &str,
        acc: f64,
        hops: usize,
        max_depth: usize,
        decay: f64,
        hits: &mut BTreeMap<String, Vec<PathHit>>,
    ) {
        let Some(edges) = self.out.get(node) else {
            return;
        };
        for e in edges {
            if on_path.contains(&e.to.as_str()) {
                continue;
            }
            let Some(target) = self.nodes.get(&e.to) else {
                continue;
            };
            let edge_val = f64::from(e.sign) * e.weight;
            let acc_next = acc * edge_val;
            if let (NodeKind::Asset, Some(symbol)) = (target.kind, target.symbol.as_ref()) {
                let contribution = acc_next * decay.powi(hops as i32 - 1);
                hits.entry(symbol.clone()).or_default().push(PathHit {
                    contribution,
                    text: format!("{text} -({edge_val:+.2})-> {symbol}"),
                });
            } else if hops < max_depth {
                let next_text = format!("{text} -({edge_val:+.2})-> {}", e.to);
                on_path.push(e.to.as_str());
                self.walk(
                    &e.to,
                    on_path,
                    &next_text,
                    acc_next,
                    hops + 1,
                    max_depth,
                    decay,
                    hits,
                );
                on_path.pop();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use at_core::testkit::sample_universe;

    const TINY: &str = r#"
[[nodes]]
id = "a"
kind = "factor"
label = "A"
[[nodes]]
id = "b"
kind = "macro"
label = "B"
[[nodes]]
id = "asset_btc"
kind = "asset"
label = "BTC"
symbol = "BTCTRY"
[[nodes]]
id = "asset_gold"
kind = "asset"
label = "Gold"
symbol = "XAUTRY_G"
[[edges]]
from = "a"
to = "b"
sign = -1
weight = 0.5
[[edges]]
from = "b"
to = "asset_btc"
sign = -1
weight = 0.8
[[edges]]
from = "a"
to = "asset_btc"
sign = 1
weight = 0.1
[[edges]]
from = "a"
to = "asset_gold"
sign = 1
weight = 0.5
"#;

    fn tiny() -> ExposureGraph {
        ExposureGraph::from_toml_str(TINY, &sample_universe()).unwrap()
    }

    fn seed(id: &str, d: Move, s: f64) -> Seed {
        Seed {
            node_id: id.into(),
            direction: d,
            strength: s,
        }
    }

    #[test]
    fn propagation_math() {
        let g = tiny();
        assert_eq!((g.node_count(), g.edge_count()), (4, 4));
        let r = g.propagate(&[seed("a", Move::Up, 1.0)], 3, 0.6);
        let btc = r.iter().find(|p| p.symbol == "BTCTRY").unwrap();
        // two-hop path: (-0.5)(-0.8) * 0.6 = 0.24; direct: 0.1 => 0.34
        assert!((btc.impact - 0.34).abs() < 1e-12, "{}", btc.impact);
        assert_eq!(btc.paths.len(), 2);
        assert!(
            btc.paths[0].starts_with("a[up 1.00] -(-0.50)-> b -(-0.80)-> BTCTRY"),
            "{:?}",
            btc.paths
        );
        let gold = r.iter().find(|p| p.symbol == "XAUTRY_G").unwrap();
        assert!((gold.impact - 0.5).abs() < 1e-12);
        // sorted by |impact|
        assert_eq!(r[0].symbol, "XAUTRY_G");
    }

    #[test]
    fn direction_and_strength_scale_linearly() {
        let g = tiny();
        let r = g.propagate(&[seed("a", Move::Down, 0.5)], 3, 0.6);
        let gold = r.iter().find(|p| p.symbol == "XAUTRY_G").unwrap();
        assert!((gold.impact + 0.25).abs() < 1e-12);
        assert_eq!(gold.direction(), Direction::Bearish);
    }

    #[test]
    fn max_depth_limits_paths() {
        let g = tiny();
        let r = g.propagate(&[seed("a", Move::Up, 1.0)], 1, 0.6);
        let btc = r.iter().find(|p| p.symbol == "BTCTRY").unwrap();
        assert!((btc.impact - 0.1).abs() < 1e-12);
    }

    #[test]
    fn cycles_terminate() {
        let src = format!("{TINY}\n[[edges]]\nfrom = \"b\"\nto = \"a\"\nsign = 1\nweight = 0.9\n");
        let g = ExposureGraph::from_toml_str(&src, &sample_universe()).unwrap();
        let r = g.propagate(&[seed("a", Move::Up, 1.0)], 5, 0.6);
        let btc = r.iter().find(|p| p.symbol == "BTCTRY").unwrap();
        assert!(
            (btc.impact - 0.34).abs() < 1e-12,
            "cycle must not add paths: {}",
            btc.impact
        );
    }

    #[test]
    fn impact_is_clamped_and_unknown_seeds_ignored() {
        let g = tiny();
        let r = g.propagate(
            &[
                seed("a", Move::Up, 1.0),
                seed("a", Move::Up, 1.0),
                seed("nope", Move::Up, 1.0),
                seed("asset_btc", Move::Up, 1.0),
            ],
            3,
            0.6,
        );
        let gold = r.iter().find(|p| p.symbol == "XAUTRY_G").unwrap();
        assert_eq!(gold.impact, 1.0);
        assert!(r
            .iter()
            .all(|p| p.symbol == "BTCTRY" || p.symbol == "XAUTRY_G"));
    }

    #[test]
    fn keeps_only_top_three_paths() {
        let mut src = String::from(TINY);
        for i in 0..4 {
            src.push_str(&format!(
                "[[nodes]]\nid = \"m{i}\"\nkind = \"factor\"\nlabel = \"m\"\n[[edges]]\nfrom = \"a\"\nto = \"m{i}\"\nsign = 1\nweight = 0.5\n[[edges]]\nfrom = \"m{i}\"\nto = \"asset_gold\"\nsign = 1\nweight = 0.5\n"
            ));
        }
        let g = ExposureGraph::from_toml_str(&src, &sample_universe()).unwrap();
        let r = g.propagate(&[seed("a", Move::Up, 1.0)], 3, 0.6);
        let gold = r.iter().find(|p| p.symbol == "XAUTRY_G").unwrap();
        assert_eq!(gold.paths.len(), 3);
        assert!(gold.paths[0].contains("-(+0.50)-> XAUTRY_G"));
    }

    fn expect_err(src: &str, needle: &str) {
        let err = ExposureGraph::from_toml_str(src, &sample_universe())
            .unwrap_err()
            .to_string();
        assert!(err.contains(needle), "expected {needle:?} in {err:?}");
    }

    #[test]
    fn rejects_invalid_graphs() {
        expect_err(&TINY.replace("to = \"b\"", "to = \"zzz\""), "unknown node");
        expect_err(&TINY.replace("weight = 0.8", "weight = 1.5"), "weight");
        expect_err(&TINY.replace("weight = 0.8", "weight = 0.0"), "weight");
        expect_err(
            &TINY.replace("sign = -1\nweight = 0.8", "sign = 2\nweight = 0.8"),
            "sign",
        );
        expect_err(&TINY.replace("BTCTRY", "DOGETRY"), "unknown symbol");
        expect_err(&TINY.replace("XAUTRY_G", "BTCTRY"), "more than one");
        expect_err(&TINY.replace("symbol = \"BTCTRY\"\n", ""), "no symbol");
        expect_err(&TINY.replace("id = \"b\"", "id = \"a\""), "duplicate node");
        expect_err(
            &TINY.replace("id = \"b\"", "id = \"Bad Id\""),
            "invalid node id",
        );
        expect_err(
            &format!(
                "{TINY}\n[[edges]]\nfrom = \"asset_btc\"\nto = \"a\"\nsign = 1\nweight = 0.5\n"
            ),
            "leaves an asset",
        );
        expect_err(
            &format!("{TINY}\n[[edges]]\nfrom = \"a\"\nto = \"b\"\nsign = 1\nweight = 0.5\n"),
            "duplicate edge",
        );
        expect_err(
            &format!("{TINY}\n[[edges]]\nfrom = \"a\"\nto = \"a\"\nsign = 1\nweight = 0.5\n"),
            "self-loop",
        );
        expect_err(
            &TINY.replace("kind = \"macro\"", "kind = \"macro\"\nsymbol = \"BTCTRY\""),
            "must not carry",
        );
        expect_err("nodes = 3", "parse error");
    }

    #[test]
    fn seed_nodes_exclude_assets() {
        let g = tiny();
        let ids: Vec<&str> = g.seed_nodes().map(|n| n.id.as_str()).collect();
        assert_eq!(ids, vec!["a", "b"]);
    }
}
