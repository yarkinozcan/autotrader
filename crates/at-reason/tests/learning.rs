//! Continuous map learning: links that keep predicting the right move get stronger, wrong ones
//! weaker (slowly, within bounds), market-wide moves are ignored, and strong new links are found.

use at_core::testkit::sample_universe;
use at_core::{new_id, AssetUniverse, InMemoryMarketData, Timestamp};
use at_reason::graph::{ExposureGraph, Move, Seed};
use at_reason::learning::{LearningConfig, MapLearner};
use chrono::{Duration, TimeZone, Utc};

const MAP: &str = r#"
[[nodes]]
id = "policy_rate_tr"
kind = "macro"
label = "Turkish policy rate"
[[nodes]]
id = "oil_price"
kind = "factor"
label = "Oil"
[[nodes]]
id = "asset_akbnk"
kind = "asset"
label = "Akbank"
symbol = "AKBNK"
[[nodes]]
id = "asset_garan"
kind = "asset"
label = "Garanti"
symbol = "GARAN"
[[nodes]]
id = "asset_thyao"
kind = "asset"
label = "THY"
symbol = "THYAO"
[[nodes]]
id = "asset_btc"
kind = "asset"
label = "Bitcoin"
symbol = "BTCTRY"
[[edges]]
from = "policy_rate_tr"
to = "asset_akbnk"
sign = -1
weight = 0.5
[[edges]]
from = "policy_rate_tr"
to = "asset_garan"
sign = -1
weight = 0.5
"#;

fn universe() -> AssetUniverse {
    let u = sample_universe();
    let mut assets: Vec<_> = u.iter().cloned().collect();
    // Two more BIST stocks so peer averages exist.
    for sym in ["GARAN", "EREGL"] {
        let mut a = u.get("AKBNK").unwrap().clone();
        a.symbol = sym.into();
        a.name = sym.into();
        assets.push(a);
    }
    AssetUniverse::new("TRY", assets).unwrap()
}

struct World {
    md: InMemoryMarketData,
    t: Timestamp,
    px: std::collections::BTreeMap<&'static str, f64>,
}

impl World {
    fn new() -> Self {
        let mut px = std::collections::BTreeMap::new();
        for (s, p) in [
            ("AKBNK", 60.0),
            ("GARAN", 140.0),
            ("THYAO", 340.0),
            ("EREGL", 30.0),
            ("BTCTRY", 2_300_000.0),
            ("ETHTRY", 77_000.0),
            ("XAUTRY_G", 6000.0),
            ("US100", 600.0),
        ] {
            px.insert(s, p);
        }
        let w = World {
            md: InMemoryMarketData::new(),
            t: Utc.with_ymd_and_hms(2026, 1, 5, 9, 0, 0).unwrap(),
            px,
        };
        w.publish();
        w
    }
    fn publish(&self) {
        for (s, p) in &self.px {
            self.md.set_price(s, *p, self.t);
        }
    }
    /// One day passes; `moves` are returns for named symbols (others unchanged).
    fn next_day(&mut self, moves: &[(&'static str, f64)]) {
        self.t += Duration::hours(25);
        for (s, r) in moves {
            let p = self.px.get_mut(s).unwrap();
            *p *= 1.0 + r;
        }
        self.publish();
    }
}

fn seed(node: &str, dir: Move) -> Seed {
    Seed {
        node_id: node.into(),
        direction: dir,
        strength: 0.8,
    }
}

fn weight(g: &ExposureGraph, from: &str, to: &str) -> f64 {
    g.edge(from, to).map(|e| e.weight).unwrap_or(0.0)
}

#[test]
fn a_link_that_keeps_holding_gets_stronger_slowly_and_within_bounds() {
    let u = universe();
    let base = ExposureGraph::from_toml_str(MAP, &u).unwrap();
    let learner = MapLearner::new(LearningConfig::default());
    let mut w = World::new();
    let mut weights = vec![];
    for _ in 0..30 {
        // "Rate cut expected" -> map says banks up. Banks then beat other BIST stocks by 3%.
        learner.record(
            new_id(),
            "rate cut expected",
            w.t,
            &[seed("policy_rate_tr", Move::Down)],
            &base,
            &w.md,
            &u,
            3,
            0.6,
        );
        w.next_day(&[("AKBNK", 0.03), ("GARAN", 0.03)]);
        assert_eq!(learner.resolve(w.t, &w.md), 1);
        learner.step(w.t);
        weights.push(weight(
            &learner.apply(&base),
            "policy_rate_tr",
            "asset_akbnk",
        ));
    }
    assert!(
        weights[0] > 0.5 && weights[0] < 0.56,
        "first day: small change {}",
        weights[0]
    );
    for pair in weights.windows(2) {
        assert!(
            pair[1] - pair[0] <= 0.5 * 0.1 + 1e-9,
            "at most +0.1x per day"
        );
    }
    let last = *weights.last().unwrap();
    assert!(
        last > 0.7 && last <= 0.5 * 1.7 + 1e-9,
        "stronger, capped: {last}"
    );
}

#[test]
fn a_link_that_keeps_failing_weakens_but_never_disappears() {
    let u = universe();
    let base = ExposureGraph::from_toml_str(MAP, &u).unwrap();
    let learner = MapLearner::new(LearningConfig::default());
    let mut w = World::new();
    for _ in 0..40 {
        learner.record(
            new_id(),
            "rate cut expected",
            w.t,
            &[seed("policy_rate_tr", Move::Down)],
            &base,
            &w.md,
            &u,
            3,
            0.6,
        );
        w.next_day(&[("AKBNK", -0.03), ("GARAN", -0.03)]);
        learner.resolve(w.t, &w.md);
        learner.step(w.t);
    }
    let g = learner.apply(&base);
    let wt = weight(&g, "policy_rate_tr", "asset_akbnk");
    assert!((wt - 0.5 * 0.3).abs() < 1e-9, "floor at 0.3x: {wt}");
}

#[test]
fn a_market_wide_move_teaches_nothing() {
    let u = universe();
    let base = ExposureGraph::from_toml_str(MAP, &u).unwrap();
    let learner = MapLearner::new(LearningConfig::default());
    let mut w = World::new();
    for _ in 0..10 {
        learner.record(
            new_id(),
            "rate cut expected",
            w.t,
            &[seed("policy_rate_tr", Move::Down)],
            &base,
            &w.md,
            &u,
            3,
            0.6,
        );
        // Everything on the BIST rises 3%: banks did not beat their peers.
        w.next_day(&[
            ("AKBNK", 0.03),
            ("GARAN", 0.03),
            ("THYAO", 0.03),
            ("EREGL", 0.03),
        ]);
        learner.resolve(w.t, &w.md);
        learner.step(w.t);
    }
    let wt = weight(&learner.apply(&base), "policy_rate_tr", "asset_akbnk");
    assert!((wt - 0.5).abs() < 1e-9, "unchanged: {wt}");
}

#[test]
fn a_strong_new_link_is_found_and_a_weak_one_is_not() {
    let u = universe();
    let base = ExposureGraph::from_toml_str(MAP, &u).unwrap();
    assert!(base.edge("oil_price", "asset_btc").is_none());
    let learner = MapLearner::new(LearningConfig::default());
    let mut w = World::new();
    for day in 0..10 {
        learner.record(
            new_id(),
            "oil jumps",
            w.t,
            &[seed("oil_price", Move::Up)],
            &base,
            &w.md,
            &u,
            3,
            0.6,
        );
        // Bitcoin rises 2% beyond its peer every time oil news is "up"; THYAO goes either way.
        let thy = if day % 2 == 0 { 0.02 } else { -0.02 };
        w.next_day(&[("BTCTRY", 0.02), ("THYAO", thy)]);
        learner.resolve(w.t, &w.md);
        if day == 5 {
            assert!(learner.discovered(&base).is_empty(), "not enough days yet");
        }
    }
    let found = learner.discovered(&base);
    assert!(
        found
            .iter()
            .any(|e| e.from == "oil_price" && e.to == "asset_btc" && e.sign == 1),
        "{found:?}"
    );
    assert!(
        !found.iter().any(|e| e.to == "asset_thyao"),
        "coin-flip link not added"
    );
    let g = learner.apply(&base);
    assert!(
        g.edge("oil_price", "asset_btc").is_some(),
        "new link is on the map in use"
    );
    let report = learner.report(&base, w.t);
    assert!(report.contains("oil_price -> asset_btc"), "{report}");
}

#[test]
fn a_closed_market_is_measured_when_it_reopens() {
    let u = universe();
    let base = ExposureGraph::from_toml_str(MAP, &u).unwrap();
    let learner = MapLearner::new(LearningConfig::default());
    let w = World::new();
    learner.record(
        new_id(),
        "rate cut expected",
        w.t,
        &[seed("policy_rate_tr", Move::Down)],
        &base,
        &w.md,
        &u,
        3,
        0.6,
    );
    // 30 hours later only crypto has new prices (weekend): the story keeps waiting.
    let later = w.t + Duration::hours(30);
    w.md.set_price("BTCTRY", 2_300_000.0, later);
    assert_eq!(learner.resolve(later, &w.md), 0);
    assert_eq!(learner.pending(), 1);
    // Past max_wait it is finished with what is known.
    assert_eq!(learner.resolve(w.t + Duration::hours(97), &w.md), 1);
}

#[test]
fn learning_state_survives_a_restart() {
    let u = universe();
    let base = ExposureGraph::from_toml_str(MAP, &u).unwrap();
    let learner = MapLearner::new(LearningConfig::default());
    let mut w = World::new();
    for _ in 0..5 {
        learner.record(
            new_id(),
            "rate cut expected",
            w.t,
            &[seed("policy_rate_tr", Move::Down)],
            &base,
            &w.md,
            &u,
            3,
            0.6,
        );
        w.next_day(&[("AKBNK", 0.03), ("GARAN", 0.03)]);
        learner.resolve(w.t, &w.md);
        learner.step(w.t);
    }
    learner.record(
        new_id(),
        "pending story",
        w.t,
        &[seed("policy_rate_tr", Move::Down)],
        &base,
        &w.md,
        &u,
        3,
        0.6,
    );
    let json = serde_json::to_string(&learner.snapshot()).unwrap();
    let again = MapLearner::new(LearningConfig::default());
    again.restore(serde_json::from_str(&json).unwrap());
    assert_eq!(again.pending(), 1);
    let (a, b) = (
        weight(&again.apply(&base), "policy_rate_tr", "asset_akbnk"),
        weight(&learner.apply(&base), "policy_rate_tr", "asset_akbnk"),
    );
    assert!(a > 0.5 && (a - b).abs() < 1e-9, "{a} vs {b}");
}
