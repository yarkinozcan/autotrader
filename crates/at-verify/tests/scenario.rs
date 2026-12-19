//! Regression: the shipped replay scenario must form exactly the intended events.

use std::sync::Arc;

use at_core::testkit::t0;
use at_core::{Clock, EventChange, EventState, RawItem, SimClock, SourceKind, Verifier};
use at_verify::{SourceEntry, Tier, VerificationEngine, VerifyConfig};
use serde_json::Value;

const NEWS: &str = include_str!("../../../scenarios/news.jsonl");

fn kind(s: &str) -> SourceKind {
    match s {
        "official" => SourceKind::Official,
        "news_wire" => SourceKind::NewsWire,
        "news" => SourceKind::News,
        "research" => SourceKind::Research,
        "geopolitical" => SourceKind::Geopolitical,
        _ => SourceKind::Social,
    }
}

fn items() -> Vec<RawItem> {
    NEWS.lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| {
            let v: Value = serde_json::from_str(l).expect("valid jsonl");
            let s = |k: &str| v[k].as_str().unwrap_or_default().to_string();
            let at = chrono::DateTime::parse_from_rfc3339(&s("at"))
                .expect("rfc3339")
                .to_utc();
            let mut it = at_core::testkit::raw_item(
                &s("source_id"),
                kind(&s("source_kind")),
                &s("title"),
                &s("body"),
                at,
            );
            it.lang = Some(s("lang"));
            it
        })
        .collect()
}

fn cfg() -> VerifyConfig {
    let e = |id: &str, cred, tier, can_confirm| SourceEntry {
        id: id.into(),
        credibility: cred,
        tier,
        syndication_group: None,
        can_confirm,
    };
    VerifyConfig {
        sources: vec![
            e("tcmb_press", 0.99, Tier::Official, true),
            e("newswire_intl", 0.9, Tier::PrimaryAgency, true),
            e("x_macro", 0.4, Tier::Social, false),
            e("telegram_finans", 0.3, Tier::Social, false),
            e("news_tr_finance", 0.6, Tier::Secondary, false),
            e("arxiv_crypto", 0.7, Tier::Research, false),
            e("x_crypto", 0.4, Tier::Social, false),
            e("x_geo", 0.4, Tier::Social, false),
        ],
        ..VerifyConfig::default()
    }
}

#[tokio::test]
async fn scenario_forms_the_intended_events() {
    let clock = Arc::new(SimClock::new(t0()));
    let engine = VerificationEngine::new(cfg(), clock.clone()).unwrap();
    let mut out = vec![];
    for it in items() {
        clock.set(it.received_at);
        let title = it.title.clone();
        let u = engine.process(it).await.unwrap();
        out.push((title, u));
    }
    for (t, u) in &out {
        println!(
            "{t:70} -> {:?}",
            u.as_ref().map(|u| (
                u.event.id.to_string()[..4].to_string(),
                u.event.state,
                u.change.clone()
            ))
        );
    }
    let u = |i: usize| {
        out[i]
            .1
            .as_ref()
            .unwrap_or_else(|| panic!("item {i} produced no update"))
    };
    // Rate hike story: 0,1,2,7
    assert_eq!(u(0).change, EventChange::New);
    assert_eq!(u(0).event.state, EventState::Rumor);
    assert_eq!(u(1).event.id, u(0).event.id);
    assert_eq!(u(1).event.state, EventState::Rumor);
    assert_eq!(u(2).event.id, u(0).event.id);
    assert_eq!(u(2).event.state, EventState::Developing);
    assert_eq!(u(7).event.id, u(0).event.id);
    assert_eq!(u(7).event.state, EventState::Confirmed);
    // Fair is separate.
    assert_eq!(u(3).change, EventChange::New);
    assert_ne!(u(3).event.id, u(0).event.id);
    // Quantum claim: 4,5,6
    assert_eq!(u(4).change, EventChange::New);
    assert_ne!(u(4).event.id, u(0).event.id);
    assert_eq!(u(5).event.id, u(4).event.id);
    assert_eq!(u(5).event.state, EventState::Developing);
    assert_eq!(u(6).event.id, u(4).event.id);
    assert_eq!(u(6).event.state, EventState::Debunked);
    // War: 8,9
    assert_eq!(u(8).change, EventChange::New);
    assert_eq!(u(8).event.state, EventState::Confirmed);
    for other in [0, 3, 4] {
        assert_ne!(u(8).event.id, u(other).event.id);
    }
    assert_eq!(u(9).event.id, u(8).event.id);
    let _ = clock.now();
}
