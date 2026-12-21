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
    /// Section of the map this node belongs to (e.g. "Technology & AI"). Defaults to the
    /// `category` of the file it is defined in.
    #[serde(default)]
    pub category: String,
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
    /// Section name for the nodes of this file.
    #[serde(default)]
    category: Option<String>,
    #[serde(default)]
    nodes: Vec<Node>,
    #[serde(default)]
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
    /// Sections in the order their files were loaded.
    categories: Vec<String>,
    /// Asset symbols on the map that this universe does not trade (their nodes were left out).
    skipped_symbols: Vec<String>,
}

impl ExposureGraph {
    /// Parse and validate a graph from TOML (`[[nodes]]` and `[[edges]]`) against the universe.
    ///
    /// Validation: unique snake_case node ids; asset nodes carry a symbol that exists in the
    /// universe and is unique; other nodes carry no symbol; edges reference existing nodes, have
    /// sign ±1 and weight in (0, 1], no self-loops or duplicates, and never leave an asset node.
    pub fn from_toml_str(src: &str, universe: &AssetUniverse) -> anyhow::Result<Self> {
        Self::from_sections(&[("general".to_string(), src.to_string())], universe)
    }

    /// Load a map from one TOML file, or from a folder of them (one section per file, read in
    /// file-name order; edges may connect nodes of different files).
    pub fn load(path: &std::path::Path, universe: &AssetUniverse) -> anyhow::Result<Self> {
        let mut files = Vec::new();
        if path.is_dir() {
            let mut entries: Vec<_> = std::fs::read_dir(path)
                .map_err(|e| anyhow::anyhow!("reading {}: {e}", path.display()))?
                .filter_map(Result::ok)
                .map(|e| e.path())
                .filter(|p| p.extension().is_some_and(|x| x == "toml"))
                .collect();
            entries.sort();
            anyhow::ensure!(
                !entries.is_empty(),
                "graph folder {} has no .toml files",
                path.display()
            );
            for p in entries {
                let text = std::fs::read_to_string(&p)
                    .map_err(|e| anyhow::anyhow!("reading {}: {e}", p.display()))?;
                let stem = p
                    .file_stem()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_default();
                files.push((stem, text));
            }
        } else {
            let text = std::fs::read_to_string(path)
                .map_err(|e| anyhow::anyhow!("reading {}: {e}", path.display()))?;
            files.push(("general".to_string(), text));
        }
        Self::from_sections(&files, universe)
    }

    /// Parse and validate several sections `(file name, TOML)` as one map. A section's name is
    /// its `category` key, or the file name. Asset nodes whose symbol the universe does not trade
    /// are left out (see [`ExposureGraph::skipped_symbols`]) together with the edges into them.
    pub fn from_sections(
        files: &[(String, String)],
        universe: &AssetUniverse,
    ) -> anyhow::Result<Self> {
        let mut all_nodes = Vec::new();
        let mut all_edges = Vec::new();
        let mut categories: Vec<String> = Vec::new();
        for (name, src) in files {
            let raw: RawGraph = toml::from_str(src)
                .map_err(|e| anyhow::anyhow!("graph parse error in {name}: {e}"))?;
            let category = raw.category.clone().unwrap_or_else(|| name.clone());
            for mut n in raw.nodes {
                if n.category.is_empty() {
                    n.category = category.clone();
                }
                if !categories.contains(&n.category) {
                    categories.push(n.category.clone());
                }
                all_nodes.push(n);
            }
            all_edges.extend(raw.edges);
        }
        let id_re = Regex::new(r"^[a-z][a-z0-9_]{0,63}$")?;
        let mut nodes = BTreeMap::new();
        let mut symbols = BTreeSet::new();
        let mut skipped_symbols = Vec::new();
        let mut skipped_nodes = BTreeSet::new();
        for n in all_nodes {
            if !id_re.is_match(&n.id) {
                anyhow::bail!(
                    "graph: invalid node id {:?} (snake_case, <= 64 chars)",
                    n.id
                );
            }
            match (n.kind, &n.symbol) {
                (NodeKind::Asset, Some(sym)) => {
                    if !universe.contains(sym) {
                        if !id_re.is_match(&n.id) || !skipped_nodes.insert(n.id.clone()) {
                            anyhow::bail!("graph: duplicate node id {}", n.id);
                        }
                        skipped_symbols.push(sym.clone());
                        continue;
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
        for e in all_edges {
            if skipped_nodes.contains(&e.to) && nodes.contains_key(&e.from) {
                continue; // into an asset this universe does not trade
            }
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
        skipped_symbols.sort();
        Ok(ExposureGraph {
            nodes,
            out,
            edge_count,
            categories,
            skipped_symbols,
        })
    }

    /// Load the map and add `extra` edges (pattern rules). An extra edge is skipped when either
    /// end is not on the map (for example an asset this config does not trade) or the map already
    /// has that link. Returns the map and the edges actually added.
    pub fn load_with_edges(
        path: &std::path::Path,
        universe: &AssetUniverse,
        extra: &[Edge],
    ) -> anyhow::Result<(Self, Vec<Edge>)> {
        let base = Self::load(path, universe)?;
        if extra.is_empty() {
            return Ok((base, Vec::new()));
        }
        let mut added: Vec<Edge> = Vec::new();
        for e in extra {
            let ends_known = base.nodes.contains_key(&e.from) && base.nodes.contains_key(&e.to);
            let duplicate = base
                .out
                .get(&e.from)
                .is_some_and(|v| v.iter().any(|x| x.to == e.to))
                || added.iter().any(|x| x.from == e.from && x.to == e.to);
            if ends_known && !duplicate {
                added.push(e.clone());
            }
        }
        if added.is_empty() {
            return Ok((base, added));
        }
        let mut out = base;
        for e in &added {
            // Validate as the loader would.
            anyhow::ensure!(
                e.sign == 1 || e.sign == -1,
                "pattern edge {} -> {}: sign must be 1 or -1",
                e.from,
                e.to
            );
            anyhow::ensure!(
                e.weight.is_finite() && e.weight > 0.0 && e.weight <= 1.0,
                "pattern edge {} -> {}: weight outside (0, 1]",
                e.from,
                e.to
            );
            anyhow::ensure!(
                out.nodes
                    .get(&e.from)
                    .is_some_and(|n| n.kind != NodeKind::Asset)
                    && e.from != e.to,
                "pattern edge {} -> {}: must start at a non-asset node",
                e.from,
                e.to
            );
            out.out.entry(e.from.clone()).or_default().push(e.clone());
            out.edge_count += 1;
        }
        Ok((out, added))
    }

    /// Map sections in load order.
    pub fn categories(&self) -> &[String] {
        &self.categories
    }

    /// Symbols on the map that the universe does not trade (left out).
    pub fn skipped_symbols(&self) -> &[String] {
        &self.skipped_symbols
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

    /// The edge `from -> to`, if present.
    pub fn edge(&self, from: &str, to: &str) -> Option<&Edge> {
        self.out
            .get(from)
            .and_then(|v| v.iter().find(|e| e.to == to))
    }

    /// Every edge, grouped by source node.
    pub fn edges(&self) -> impl Iterator<Item = &Edge> {
        self.out.values().flatten()
    }

    /// Node id of the asset node for `symbol`.
    pub fn asset_node(&self, symbol: &str) -> Option<&str> {
        self.nodes
            .values()
            .find(|n| n.kind == NodeKind::Asset && n.symbol.as_deref() == Some(symbol))
            .map(|n| n.id.as_str())
    }

    /// Like [`propagate`](Self::propagate), but per asset every path's signed contribution and
    /// the edges it used (as `"from->to"` keys). Used to learn which links held.
    pub fn path_edges(
        &self,
        seeds: &[Seed],
        max_depth: usize,
        decay: f64,
    ) -> BTreeMap<String, Vec<(f64, Vec<String>)>> {
        let mut out: BTreeMap<String, Vec<(f64, Vec<String>)>> = BTreeMap::new();
        for seed in seeds {
            let Some(node) = self.nodes.get(&seed.node_id) else {
                continue;
            };
            if node.kind == NodeKind::Asset || !seed.strength.is_finite() {
                continue;
            }
            let acc = seed.strength.clamp(0.0, 1.0) * seed.direction.sign();
            let mut on_path = vec![node.id.as_str()];
            let mut used: Vec<String> = Vec::new();
            self.walk_edges(
                &node.id,
                &mut on_path,
                &mut used,
                acc,
                1,
                max_depth,
                decay,
                &mut out,
            );
        }
        out
    }

    #[allow(clippy::too_many_arguments)]
    fn walk_edges<'a>(
        &'a self,
        node: &str,
        on_path: &mut Vec<&'a str>,
        used: &mut Vec<String>,
        acc: f64,
        hops: usize,
        max_depth: usize,
        decay: f64,
        out: &mut BTreeMap<String, Vec<(f64, Vec<String>)>>,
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
            let acc_next = acc * f64::from(e.sign) * e.weight;
            used.push(format!("{}->{}", e.from, e.to));
            if let (NodeKind::Asset, Some(symbol)) = (target.kind, target.symbol.as_ref()) {
                out.entry(symbol.clone())
                    .or_default()
                    .push((acc_next * decay.powi(hops as i32 - 1), used.clone()));
            } else if hops < max_depth {
                on_path.push(e.to.as_str());
                self.walk_edges(
                    &e.to,
                    on_path,
                    used,
                    acc_next,
                    hops + 1,
                    max_depth,
                    decay,
                    out,
                );
                on_path.pop();
            }
            used.pop();
        }
    }

    /// A copy with learned link strengths applied (`multipliers` keyed `"from->to"`; weights are
    /// kept within [0.01, 1]) and learned new links added (skipped if the link already exists or
    /// an end is unknown or the source is an asset).
    pub fn with_learning(&self, multipliers: &BTreeMap<String, f64>, extra: &[Edge]) -> Self {
        let mut g = self.clone();
        for edges in g.out.values_mut() {
            for e in edges.iter_mut() {
                if let Some(m) = multipliers.get(&format!("{}->{}", e.from, e.to)) {
                    if m.is_finite() && *m > 0.0 {
                        e.weight = (e.weight * m).clamp(0.01, 1.0);
                    }
                }
            }
        }
        for e in extra {
            let ok = (e.sign == 1 || e.sign == -1)
                && e.weight.is_finite()
                && e.weight > 0.0
                && e.weight <= 1.0
                && e.from != e.to
                && g.nodes
                    .get(&e.from)
                    .is_some_and(|n| n.kind != NodeKind::Asset)
                && g.nodes.contains_key(&e.to)
                && g.edge(&e.from, &e.to).is_none();
            if ok {
                g.out.entry(e.from.clone()).or_default().push(e.clone());
                g.edge_count += 1;
            }
        }
        g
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

    #[test]
    fn assets_the_universe_does_not_trade_are_left_out() {
        // The map may cover more assets than a given setup trades: those nodes are skipped,
        // with the edges into them, instead of failing start-up.
        let src = TINY.replace("XAUTRY_G", "DOGETRY");
        let g = ExposureGraph::from_toml_str(&src, &sample_universe()).unwrap();
        assert_eq!(g.skipped_symbols(), ["DOGETRY"]);
        assert!(g.node("asset_gold").is_none());
        let r = g.propagate(&[seed("a", Move::Up, 1.0)], 3, 0.6);
        assert!(r
            .iter()
            .all(|p| p.symbol != "DOGETRY" && p.symbol != "XAUTRY_G"));
    }

    #[test]
    fn sections_from_several_files_form_one_map() {
        let core =
            "category = \"Core\"\n[[nodes]]\nid = \"rates\"\nkind = \"macro\"\nlabel = \"Rates\"\n"
                .to_string();
        let gold = "category = \"Gold\"\n[[nodes]]\nid = \"asset_gold\"\nkind = \"asset\"\nlabel = \"Gold\"\nsymbol = \"XAUTRY_G\"\n[[edges]]\nfrom = \"rates\"\nto = \"asset_gold\"\nsign = -1\nweight = 0.5\n".to_string();
        let g = ExposureGraph::from_sections(
            &[("00_core".into(), core), ("50_gold".into(), gold)],
            &sample_universe(),
        )
        .unwrap();
        assert_eq!(g.categories(), ["Core", "Gold"]);
        assert_eq!(g.node("rates").unwrap().category, "Core");
        assert_eq!(g.node("asset_gold").unwrap().category, "Gold");
        // The edge crosses sections.
        let r = g.propagate(&[seed("rates", Move::Up, 1.0)], 3, 0.6);
        assert_eq!(r[0].symbol, "XAUTRY_G");
        assert!(r[0].impact < 0.0);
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
