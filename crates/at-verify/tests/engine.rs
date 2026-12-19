//! End-to-end behaviour of `VerificationEngine` through the `Verifier` trait.

use std::sync::Arc;

use at_core::testkit::{raw_item, t0};
use at_core::Clock;
use at_core::{EventChange, EventState, EventUpdate, RawItem, SimClock, SourceKind, Verifier};
use at_verify::{SourceEntry, Tier, VerificationEngine, VerifyConfig};
use chrono::Duration;

fn entry(id: &str, cred: f64, tier: Tier, group: Option<&str>, can_confirm: bool) -> SourceEntry {
    SourceEntry {
        id: id.into(),
        credibility: cred,
        tier,
        syndication_group: group.map(String::from),
        can_confirm,
    }
}

fn cfg() -> VerifyConfig {
    VerifyConfig {
        sources: vec![
            entry("tcmb_press", 0.99, Tier::Official, None, true),
            entry("reuters", 0.9, Tier::PrimaryAgency, Some("wire_r"), true),
            entry("wire_a", 0.7, Tier::Secondary, Some("wire_x"), false),
            entry("wire_b", 0.7, Tier::Secondary, Some("wire_x"), false),
            entry("news1", 0.6, Tier::Secondary, None, false),
            entry("news2", 0.6, Tier::Secondary, None, false),
            entry("x_macro", 0.4, Tier::Social, None, false),
            entry("arxiv", 0.7, Tier::Research, None, false),
        ],
        ..VerifyConfig::default()
    }
}

struct Harness {
    clock: Arc<SimClock>,
    engine: VerificationEngine,
}

impl Harness {
    fn new() -> Self {
        Self::with(cfg())
    }

    fn with(cfg: VerifyConfig) -> Self {
        let clock = Arc::new(SimClock::new(t0()));
        let engine = VerificationEngine::new(cfg, clock.clone()).expect("valid config");
        Harness { clock, engine }
    }

    fn item(&self, src: &str, kind: SourceKind, title: &str, body: &str) -> RawItem {
        raw_item(src, kind, title, body, self.clock.now())
    }

    async fn send(
        &self,
        src: &str,
        kind: SourceKind,
        title: &str,
        body: &str,
    ) -> Option<EventUpdate> {
        self.engine
            .process(self.item(src, kind, title, body))
            .await
            .expect("process")
    }

    async fn news(&self, src: &str, title: &str) -> Option<EventUpdate> {
        self.send(src, SourceKind::News, title, "").await
    }
}

const RUMOR_TR: &str = "TCMB faiz artırımına gidecek";
const RUMOR_EN: &str = "Central bank expected to hike rates";

#[tokio::test]
async fn first_item_creates_event_with_title_and_summary() {
    let h = Harness::new();
    let long = "x ".repeat(400);
    let u = h
        .send("news1", SourceKind::News, RUMOR_TR, "kısa gövde")
        .await
        .unwrap();
    assert_eq!(u.change, EventChange::New);
    assert_eq!(u.event.title, RUMOR_TR);
    assert_eq!(u.event.state, EventState::Rumor);
    assert_eq!(u.event.independent_sources, 1);
    assert_eq!(u.event.first_seen, t0());
    assert_eq!(u.event.summary, "kısa gövde");
    assert_eq!(u.trigger_item.source_id, "news1");
    // A longer body from another source replaces the summary, capped at 280 chars.
    let u2 = h
        .send(
            "news2",
            SourceKind::News,
            "TCMB faiz artırımı yapacak",
            &long,
        )
        .await
        .unwrap();
    assert_eq!(u2.event.id, u.event.id);
    assert_eq!(u2.event.summary.chars().count(), 280);
    assert_eq!(u2.event.title, RUMOR_TR);
    assert_eq!(u2.event.item_ids.len(), 2);
}

#[tokio::test]
async fn empty_summary_falls_back_to_title() {
    let h = Harness::new();
    let u = h.news("news1", RUMOR_EN).await.unwrap();
    assert_eq!(u.event.summary, RUMOR_EN);
}

#[tokio::test]
async fn english_paraphrases_cluster_and_unrelated_stays_apart() {
    let h = Harness::new();
    let a = h
        .news("news1", "Quantum computer breaks ECDSA")
        .await
        .unwrap();
    let b = h
        .news(
            "news2",
            "ECDSA broken by quantum computer, researchers claim",
        )
        .await
        .unwrap();
    assert_eq!(a.event.id, b.event.id);
    let c = h
        .news(
            "x_macro:bob",
            "Explosion reported at Iranian nuclear facility",
        )
        .await
        .unwrap();
    assert_eq!(c.change, EventChange::New);
    assert_ne!(c.event.id, a.event.id);
    assert_eq!(h.engine.active_events().unwrap(), 2);
}

#[tokio::test]
async fn turkish_paraphrases_cluster_despite_case_and_diacritics() {
    let h = Harness::new();
    let a = h.news("news1", RUMOR_TR).await.unwrap();
    let b = h
        .news("news2", "MERKEZ BANKASI FAIZ ARTIRIMI YAPACAK: KULIS")
        .await
        .unwrap();
    assert_eq!(a.event.id, b.event.id);
    assert_eq!(
        b.change,
        EventChange::StateChanged {
            from: EventState::Rumor
        }
    );
}

#[tokio::test]
async fn cross_language_report_joins_the_event() {
    let h = Harness::new();
    let a = h.news("news1", RUMOR_TR).await.unwrap();
    let b = h
        .news("news2", "TCMB expected to hike interest rates")
        .await
        .unwrap();
    assert_eq!(a.event.id, b.event.id);
}

#[tokio::test]
async fn exact_repeat_from_same_source_is_dropped() {
    let h = Harness::new();
    assert!(h.news("news1", RUMOR_EN).await.is_some());
    assert!(h.news("news1", RUMOR_EN).await.is_none());
    // Case/punctuation variations fold to the same text.
    assert!(h
        .news("news1", "CENTRAL BANK expected to hike rates!!")
        .await
        .is_none());
    // The same text from another source is not a repeat.
    assert!(h.news("news2", RUMOR_EN).await.is_some());
}

#[tokio::test]
async fn syndicated_copies_count_once() {
    let h = Harness::new();
    let a = h
        .news("wire_a", "Quantum computer breaks ECDSA")
        .await
        .unwrap();
    assert_eq!(a.event.independent_sources, 1);
    let b = h
        .news(
            "wire_b",
            "ECDSA broken by quantum computer, researchers claim",
        )
        .await;
    assert!(b.is_none(), "same-group repeat must not emit: {b:?}");
    // A genuinely independent source then does corroborate.
    let c = h
        .news(
            "x_macro:eve",
            "Quantum computer breaks ECDSA, claims researcher",
        )
        .await
        .unwrap();
    assert_eq!(
        c.change,
        EventChange::StateChanged {
            from: EventState::Rumor
        }
    );
    assert_eq!(c.event.independent_sources, 2);
    assert_eq!(c.event.source_ids, vec!["wire_a", "wire_b", "x_macro:eve"]);
}

#[tokio::test]
async fn many_accounts_of_one_social_feed_do_not_fake_independence() {
    let h = Harness::new();
    let a = h.news("x_macro:a", RUMOR_EN).await.unwrap();
    assert_eq!(a.event.state, EventState::Rumor);
    for who in ["b", "c", "d", "e"] {
        let u = h
            .news(
                &format!("x_macro:{who}"),
                "Central bank set to raise interest rates, sources say",
            )
            .await;
        assert!(u.is_none(), "account {who} must not count as independent");
    }
}

#[tokio::test]
async fn two_weak_independent_sources_stay_rumor_but_corroborate() {
    let h = Harness::new();
    h.send("tg:chan1", SourceKind::Social, RUMOR_EN, "")
        .await
        .unwrap();
    let u = h
        .send(
            "x:acct",
            SourceKind::Social,
            "Central bank set to raise interest rates",
            "",
        )
        .await
        .unwrap();
    assert_eq!(u.change, EventChange::Corroborated);
    assert_eq!(u.event.state, EventState::Rumor);
    assert_eq!(u.event.independent_sources, 2);
    // noisy-OR of 0.3 and 0.3
    assert!((u.event.credibility - 0.51).abs() < 1e-9);
}

#[tokio::test]
async fn rumor_to_developing_to_confirmed() {
    let h = Harness::new();
    let a = h.news("x_macro:alice", RUMOR_EN).await.unwrap();
    assert_eq!(
        (a.change.clone(), a.event.state),
        (EventChange::New, EventState::Rumor)
    );

    let b = h
        .news(
            "news1",
            "Central bank set to raise interest rates, sources say",
        )
        .await
        .unwrap();
    assert_eq!(
        b.change,
        EventChange::StateChanged {
            from: EventState::Rumor
        }
    );
    assert_eq!(b.event.state, EventState::Developing);
    assert!((b.event.credibility - (1.0 - 0.6 * 0.4)).abs() < 1e-9);

    let c = h
        .send(
            "tcmb_press",
            SourceKind::Official,
            "TCMB: politika faizi artırıldı, central bank hikes rates",
            "",
        )
        .await
        .unwrap();
    assert_eq!(c.event.id, a.event.id);
    assert_eq!(
        c.change,
        EventChange::StateChanged {
            from: EventState::Developing
        }
    );
    assert_eq!(c.event.state, EventState::Confirmed);
    assert_eq!(c.event.independent_sources, 3);
}

#[tokio::test]
async fn single_official_item_confirms_immediately() {
    let h = Harness::new();
    let u = h
        .send("tcmb_press", SourceKind::Official, RUMOR_EN, "")
        .await
        .unwrap();
    assert_eq!(u.change, EventChange::New);
    assert_eq!(u.event.state, EventState::Confirmed);
}

#[tokio::test]
async fn unregistered_official_kind_cannot_confirm() {
    let h = Harness::new();
    h.news("news1", RUMOR_EN).await.unwrap();
    let u = h
        .send(
            "some_ministry",
            SourceKind::Official,
            "Central bank set to raise interest rates",
            "",
        )
        .await
        .unwrap();
    assert_eq!(
        u.event.state,
        EventState::Developing,
        "0.95 credibility counts as a source but never confirms"
    );
}

#[tokio::test]
async fn official_denial_debunks_even_though_it_is_similar() {
    let h = Harness::new();
    let r = h.news("news1", RUMOR_TR).await.unwrap();
    let d = h
        .send(
            "tcmb_press",
            SourceKind::Official,
            "TCMB: faiz artırımı iddiaları asılsız",
            "",
        )
        .await
        .unwrap();
    assert_eq!(d.event.id, r.event.id);
    assert_eq!(
        d.change,
        EventChange::StateChanged {
            from: EventState::Rumor
        }
    );
    assert_eq!(d.event.state, EventState::Debunked);
}

#[tokio::test]
async fn denials_in_english_and_turkish_phrasings() {
    let cases = [
        (
            "TCMB faiz artırımına gidecek",
            "TCMB faiz artırımı haberlerini yalanladı",
        ),
        (
            "TCMB faiz artırımına gidecek",
            "Merkez Bankası: faiz artırımına gideceği doğru değil",
        ),
        (
            "Central bank expected to hike rates",
            "Central bank denies it will hike rates",
        ),
        (
            "Central bank expected to hike rates",
            "Central bank has no plans to hike rates",
        ),
        (
            "Quantum computer breaks ECDSA",
            "Reuters: claim that quantum computer broke ECDSA is not true",
        ),
        (
            "Quantum computer breaks ECDSA",
            "Fake report: no quantum computer has broken ECDSA",
        ),
    ];
    for (rumor, denial) in cases {
        let h = Harness::new();
        h.news("news1", rumor).await.unwrap();
        // Reuters is a can_confirm primary agency.
        let d = h
            .send("reuters", SourceKind::NewsWire, denial, "")
            .await
            .unwrap();
        assert_eq!(d.event.state, EventState::Debunked, "{denial}");
        assert_eq!(
            h.engine.active_events().unwrap(),
            1,
            "{denial} must match the rumor, not open a new event"
        );
    }
}

#[tokio::test]
async fn denial_debunks_from_developing_and_confirmed() {
    let h = Harness::new();
    h.news("x_macro:a", RUMOR_EN).await.unwrap();
    let dev = h
        .news(
            "news1",
            "Central bank set to raise interest rates, sources say",
        )
        .await
        .unwrap();
    assert_eq!(dev.event.state, EventState::Developing);
    let d = h
        .send(
            "tcmb_press",
            SourceKind::Official,
            "Central bank denies rate hike report",
            "",
        )
        .await
        .unwrap();
    assert_eq!(
        d.change,
        EventChange::StateChanged {
            from: EventState::Developing
        }
    );
    assert_eq!(d.event.state, EventState::Debunked);

    let h = Harness::new();
    let c = h
        .send(
            "reuters",
            SourceKind::NewsWire,
            "Quantum computer breaks ECDSA",
            "",
        )
        .await
        .unwrap();
    assert_eq!(c.event.state, EventState::Confirmed);
    let d = h
        .send(
            "tcmb_press",
            SourceKind::Official,
            "Claim that quantum computer breaks ECDSA is false report, denied",
            "",
        )
        .await
        .unwrap();
    assert_eq!(
        d.change,
        EventChange::StateChanged {
            from: EventState::Confirmed
        }
    );
}

#[tokio::test]
async fn debunked_is_terminal() {
    let h = Harness::new();
    h.news("news1", RUMOR_EN).await.unwrap();
    h.send(
        "tcmb_press",
        SourceKind::Official,
        "Central bank denies it will hike rates",
        "",
    )
    .await
    .unwrap();
    // Later corroboration and even an official report of the same text change nothing.
    assert!(h
        .news(
            "news2",
            "Central bank set to raise interest rates, sources say"
        )
        .await
        .is_none());
    assert!(h
        .send(
            "reuters",
            SourceKind::NewsWire,
            "Central bank expected to raise rates",
            ""
        )
        .await
        .is_none());
}

#[tokio::test]
async fn unofficial_denial_neither_debunks_nor_corroborates() {
    let h = Harness::new();
    h.news("news1", RUMOR_EN).await.unwrap();
    let u = h
        .news("news2", "Central bank denies it will hike rates, blog says")
        .await;
    assert!(u.is_none());
    // The denial did not count as a supporting independent source.
    let v = h
        .news(
            "x_macro:z",
            "Central bank set to raise interest rates, sources say",
        )
        .await
        .unwrap();
    assert_eq!(v.event.independent_sources, 2);
    assert_eq!(v.event.state, EventState::Developing);
}

#[tokio::test]
async fn orphan_official_denial_creates_a_debunked_event() {
    let h = Harness::new();
    let d = h
        .send(
            "tcmb_press",
            SourceKind::Official,
            "TCMB: Bitcoin yasağı iddiaları asılsız",
            "",
        )
        .await
        .unwrap();
    assert_eq!(d.change, EventChange::New);
    assert_eq!(d.event.state, EventState::Debunked);
    // The rumor arriving afterwards attaches to the debunked event and is swallowed.
    assert!(h
        .news("news1", "TCMB Bitcoin yasağı getirecek")
        .await
        .is_none());
}

#[tokio::test]
async fn window_expiry_starts_a_fresh_event() {
    let h = Harness::new();
    let a = h.news("news1", RUMOR_EN).await.unwrap();
    h.clock.advance(Duration::hours(71));
    // Activity inside the window keeps the event alive (sliding window).
    let b = h
        .news("news2", "Central bank set to raise interest rates")
        .await
        .unwrap();
    assert_eq!(b.event.id, a.event.id);
    h.clock.advance(Duration::hours(73));
    let c = h.news("news1", RUMOR_EN).await.unwrap();
    assert_eq!(c.change, EventChange::New);
    assert_ne!(c.event.id, a.event.id);
    assert_eq!(h.engine.active_events().unwrap(), 1);
}

#[tokio::test]
async fn record_outcome_moves_weights_and_is_idempotent() {
    let h = Harness::new();
    let w0 = h.engine.source_weight("news1", SourceKind::News).unwrap();
    let a = h.news("news1", RUMOR_EN).await.unwrap();
    h.news("x_macro:q", "Central bank set to raise interest rates")
        .await
        .unwrap();
    let x0 = h
        .engine
        .source_weight("x_macro:q", SourceKind::Social)
        .unwrap();

    h.engine.record_outcome(a.event.id, false).await.unwrap();
    assert!(h.engine.source_weight("news1", SourceKind::News).unwrap() < w0);
    assert!(
        h.engine
            .source_weight("x_macro:q", SourceKind::Social)
            .unwrap()
            < x0
    );
    let after = h.engine.source_weight("news1", SourceKind::News).unwrap();

    // Prior 0.6, k=20 -> Beta(12, 8); one miss -> 12/21.
    assert!((after - 12.0 / 21.0).abs() < 1e-9);
    h.engine.record_outcome(a.event.id, false).await.unwrap();
    assert_eq!(
        h.engine.source_weight("news1", SourceKind::News).unwrap(),
        after,
        "second call ignored"
    );
}

#[tokio::test]
async fn accurate_outcome_raises_weights_and_unknown_event_errors() {
    let h = Harness::new();
    let a = h.news("news1", RUMOR_EN).await.unwrap();
    h.engine.record_outcome(a.event.id, true).await.unwrap();
    assert!(
        (h.engine.source_weight("news1", SourceKind::News).unwrap() - 13.0 / 21.0).abs() < 1e-9
    );
    assert!(h
        .engine
        .record_outcome(at_core::new_id(), true)
        .await
        .is_err());
}

#[tokio::test]
async fn record_outcome_works_after_the_event_left_the_window() {
    let h = Harness::new();
    let a = h.news("news1", RUMOR_EN).await.unwrap();
    h.clock.advance(Duration::hours(80));
    h.news("news2", "Explosion reported at Iranian nuclear facility")
        .await
        .unwrap();
    h.engine.record_outcome(a.event.id, true).await.unwrap();
    assert!(h.engine.source_weight("news1", SourceKind::News).unwrap() > 0.6);
}

#[tokio::test]
async fn denier_is_rewarded_when_the_event_was_false() {
    let h = Harness::new();
    let r = h.news("news1", RUMOR_EN).await.unwrap();
    h.send(
        "tcmb_press",
        SourceKind::Official,
        "Central bank denies it will hike rates",
        "",
    )
    .await
    .unwrap();
    let before = h
        .engine
        .source_weight("tcmb_press", SourceKind::Official)
        .unwrap();
    h.engine.record_outcome(r.event.id, false).await.unwrap();
    assert!(
        h.engine
            .source_weight("tcmb_press", SourceKind::Official)
            .unwrap()
            > before
    );
}

#[tokio::test]
async fn a_discredited_confirmer_loses_the_right_to_confirm() {
    let mut c = cfg();
    c.sources
        .push(entry("agency_x", 0.88, Tier::PrimaryAgency, None, true));
    let h = Harness::with(c);
    let first = h
        .send(
            "agency_x",
            SourceKind::NewsWire,
            "Quantum computer breaks ECDSA",
            "",
        )
        .await
        .unwrap();
    assert_eq!(first.event.state, EventState::Confirmed);
    h.engine
        .record_outcome(first.event.id, false)
        .await
        .unwrap();
    h.engine
        .record_outcome(
            h.send(
                "agency_x",
                SourceKind::NewsWire,
                "Explosion at Iranian nuclear facility",
                "",
            )
            .await
            .unwrap()
            .event
            .id,
            false,
        )
        .await
        .unwrap();
    // Weight is now 17.6/22 = 0.8 < 0.85.
    let u = h
        .send(
            "agency_x",
            SourceKind::NewsWire,
            "Binance hacked, withdrawals suspended",
            "",
        )
        .await
        .unwrap();
    assert_eq!(u.event.state, EventState::Rumor);
}

#[tokio::test]
async fn content_free_items_are_ignored() {
    let h = Harness::new();
    assert!(h.news("news1", "").await.is_none());
    assert!(h.news("news1", "the of and").await.is_none());
    assert_eq!(h.engine.active_events().unwrap(), 0);
}

#[tokio::test]
async fn invalid_config_is_rejected_by_constructor() {
    let clock = Arc::new(SimClock::new(t0()));
    let bad = VerifyConfig {
        similarity_threshold: 2.0,
        ..VerifyConfig::default()
    };
    assert!(VerificationEngine::new(bad, clock).is_err());
}

#[tokio::test]
async fn active_event_cap_evicts_oldest() {
    let h = Harness::with(VerifyConfig {
        max_active_events: 2,
        ..cfg()
    });
    let a = h
        .news("news1", "Quantum computer breaks ECDSA")
        .await
        .unwrap();
    h.clock.advance(Duration::minutes(1));
    h.news("news1", "Explosion reported at Iranian nuclear facility")
        .await
        .unwrap();
    h.clock.advance(Duration::minutes(1));
    h.news("news1", "Binance hacked, withdrawals suspended")
        .await
        .unwrap();
    assert_eq!(h.engine.active_events().unwrap(), 2);
    // The evicted event's outcome is still recordable from the archive.
    h.engine.record_outcome(a.event.id, true).await.unwrap();
}

/// Scenario replayed on two fresh engines must give the same decisions (ids excluded).
async fn scenario() -> Vec<(EventChange, EventState, u32, String)> {
    let h = Harness::new();
    let script: Vec<(&str, SourceKind, &str)> = vec![
        ("x_macro:a", SourceKind::Social, RUMOR_TR),
        (
            "news1",
            SourceKind::News,
            "Central bank set to raise interest rates",
        ),
        ("wire_a", SourceKind::News, "Quantum computer breaks ECDSA"),
        (
            "wire_b",
            SourceKind::News,
            "ECDSA broken by quantum computer",
        ),
        (
            "tcmb_press",
            SourceKind::Official,
            "TCMB: faiz artırımı iddiaları asılsız",
        ),
        (
            "news2",
            SourceKind::News,
            "Explosion reported at Iranian nuclear facility",
        ),
        (
            "reuters",
            SourceKind::NewsWire,
            "Blast at Iran nuclear site, state media report",
        ),
        ("news1", SourceKind::News, RUMOR_TR),
    ];
    let mut out = vec![];
    for (i, (s, k, t)) in script.into_iter().enumerate() {
        h.clock.advance(Duration::minutes(i as i64));
        if let Some(u) = h.send(s, k, t, "").await {
            out.push((
                u.change,
                u.event.state,
                u.event.independent_sources,
                format!("{:.12}", u.event.credibility),
            ));
        }
    }
    out
}

#[tokio::test]
async fn identical_inputs_give_identical_states() {
    let a = scenario().await;
    let b = scenario().await;
    assert!(a.len() >= 5);
    assert_eq!(a, b);
}

#[tokio::test]
async fn learned_credibility_survives_export_and_import() {
    use at_core::Verifier;
    let clock = std::sync::Arc::new(at_core::SimClock::new(at_core::testkit::t0()));
    let mut cfg = at_verify::VerifyConfig::default();
    cfg.sources.push(at_verify::SourceEntry {
        id: "blog".into(),
        credibility: 0.5,
        tier: at_verify::Tier::Secondary,
        syndication_group: None,
        can_confirm: false,
    });
    let a = at_verify::VerificationEngine::new(cfg.clone(), clock.clone()).unwrap();
    let item = at_core::testkit::raw_item(
        "blog",
        at_core::SourceKind::News,
        "Central bank to hike rates",
        "Rate hike expected this month",
        at_core::testkit::t0(),
    );
    let upd = a.process(item).await.unwrap().unwrap();
    a.record_outcome(upd.event.id, false).await.unwrap();
    let learned = a.source_weight("blog", at_core::SourceKind::News).unwrap();
    assert!(learned < 0.5);

    let saved = a.export_credibility().unwrap();
    let b = at_verify::VerificationEngine::new(cfg, clock).unwrap();
    assert_eq!(b.import_credibility(&saved).unwrap(), 1);
    assert_eq!(
        b.source_weight("blog", at_core::SourceKind::News).unwrap(),
        learned
    );
    let report = b.source_report().unwrap();
    let row = report.iter().find(|r| r.0 == "blog").unwrap();
    assert_eq!(row.1, Some(0.5));
    assert_eq!(row.2, Some(learned));
}

#[tokio::test]
async fn warm_start_rebuilds_stories_with_their_original_ids() {
    use at_core::Verifier;
    let clock = Arc::new(SimClock::new(t0()));
    let mut c = cfg();
    c.sources
        .push(entry("blog", 0.5, Tier::Secondary, None, false));
    c.sources
        .push(entry("paper", 0.6, Tier::Secondary, None, false));
    let before = VerificationEngine::new(c.clone(), clock.clone()).unwrap();

    // Before the restart: a story and an unrelated one, journaled with their event ids.
    let i1 = raw_item(
        "blog",
        SourceKind::News,
        "Central bank to hike rates in March",
        "The central bank will raise interest rates next month",
        t0(),
    );
    let i2 = raw_item(
        "paper",
        SourceKind::News,
        "Football club signs new striker",
        "The club announced a new striker today",
        t0() + Duration::minutes(5),
    );
    let mut history = Vec::new();
    for it in [i1, i2] {
        let up = before.process(it.clone()).await.unwrap().unwrap();
        history.push((it, Some(up.event.id)));
    }
    let rate_story = history[0].1.unwrap();
    // The rate story's outcome was already learned before the restart.
    before.record_outcome(rate_story, true).await.unwrap();

    // After the restart, one hour later.
    clock.set(t0() + Duration::hours(1));
    let after = VerificationEngine::new(c, clock.clone()).unwrap();
    let warm = after.warm_start(history, &[rate_story]).unwrap();
    assert_eq!(warm.items, 2);
    assert_eq!(warm.active_events, 2);

    // A follow-up from another source joins the SAME story (same id), not a new one.
    let follow = raw_item(
        "paper",
        SourceKind::News,
        "Central bank set to hike interest rates",
        "Rates to rise next month, the central bank said",
        t0() + Duration::hours(1),
    );
    let up = after.process(follow).await.unwrap().unwrap();
    assert_eq!(up.event.id, rate_story);
    assert_ne!(up.change, EventChange::New);
    assert_eq!(up.event.independent_sources, 2);

    // Its outcome is not learned a second time.
    let w = after.source_weight("blog", SourceKind::News).unwrap();
    after.record_outcome(rate_story, true).await.unwrap();
    assert_eq!(after.source_weight("blog", SourceKind::News).unwrap(), w);
}

#[tokio::test]
async fn warm_start_drops_stories_older_than_the_window() {
    let clock = Arc::new(SimClock::new(t0()));
    let mut c = cfg();
    c.sources
        .push(entry("blog", 0.5, Tier::Secondary, None, false));
    let old = raw_item(
        "blog",
        SourceKind::News,
        "Central bank to hike rates in March",
        "The central bank will raise interest rates",
        t0(),
    );
    clock.set(t0() + Duration::hours(i64::from(c.window_hours) + 1));
    let after = VerificationEngine::new(c, clock).unwrap();
    let warm = after
        .warm_start(vec![(old, Some(at_core::new_id()))], &[])
        .unwrap();
    assert_eq!((warm.items, warm.active_events), (1, 0));
}
