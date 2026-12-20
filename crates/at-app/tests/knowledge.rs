//! Patterns are checked against price history: a pattern that held adds its rule to the map, one
//! that did not stays off.

use at_app::AppConfig;
use at_reason::knowledge::{day, weekdays, DailySeries};
use at_reason::{Move, Seed};

fn setup(lira_jumps_after_elections: bool) -> (tempfile::TempDir, AppConfig) {
    std::env::set_current_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/../..")).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = AppConfig::load(std::path::Path::new("config/live-paper.toml")).unwrap();
    cfg.platform.data_dir = dir.path().to_path_buf();
    let elections = cfg.knowledge.load_episodes().unwrap();
    let elections: Vec<_> = elections
        .iter()
        .filter(|e| e.tags.contains(&"election".to_string()))
        .map(|e| e.date)
        .collect();
    // USD/TRY drifting up 0.08% a day; optionally +6% in the days after each election.
    let mut v = 2.0;
    let pts = weekdays(day(2013, 1, 1), day(2026, 12, 18))
        .into_iter()
        .map(|d| {
            v *= 1.0008;
            let jumps = if lira_jumps_after_elections {
                elections
                    .iter()
                    .filter(|e| d > **e + chrono::Duration::days(3))
                    .count() as i32
            } else {
                0
            };
            (d, v * 1.06f64.powi(jumps))
        })
        .collect();
    let hist = dir.path().join("history");
    std::fs::create_dir_all(&hist).unwrap();
    std::fs::write(hist.join("USDTRY.csv"), DailySeries::new(pts).to_csv()).unwrap();
    (dir, cfg)
}

fn usdtry_impact(cfg: &AppConfig) -> (f64, usize) {
    let universe = cfg.universe().unwrap();
    let (graph, k) = cfg
        .load_graph_and_knowledge(&universe, day(2026, 12, 20))
        .unwrap();
    let r = graph.propagate(
        &[Seed {
            node_id: "tr_election_cycle".into(),
            direction: Move::Up,
            strength: 1.0,
        }],
        3,
        0.6,
    );
    let impact = r
        .iter()
        .find(|p| p.symbol == "USDTRY")
        .map_or(0.0, |p| p.impact);
    (impact, k.unwrap().edges.len())
}

#[test]
fn an_election_pattern_that_held_strengthens_the_map() {
    let (_held_dir, held) = setup(true);
    let (_flat_dir, flat) = setup(false);
    let (with_rule, rules_on) = usdtry_impact(&held);
    let (without, rules_off) = usdtry_impact(&flat);
    assert_eq!(rules_on, 1, "the election rule is on");
    assert_eq!(rules_off, 0, "no evidence: the rule stays off");
    assert!(
        with_rule > without && without > 0.0,
        "{with_rule} vs {without}"
    );

    // The report says why.
    let k = at_app::knowledge::build_knowledge(
        &held.knowledge,
        &held.platform.data_dir,
        day(2026, 12, 20),
    )
    .unwrap();
    let r = k
        .reports
        .iter()
        .find(|r| r.id == "election_easing_weakens_lira")
        .unwrap();
    assert_eq!(r.held, r.tests.len());
    assert!(r.tests.len() >= 7, "{}", r.tests.len());
    // All held, but older elections count less and the prior is neutral: confident, not certain.
    assert!(r.reliability > 0.75, "{}", r.reliability);
}
