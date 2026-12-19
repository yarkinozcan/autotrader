use at_core::testkit::*;
use at_core::*;
use chrono::Duration;

#[test]
fn round_qty_respects_lot_and_min() {
    let u = sample_universe();
    let btc = u.get("BTCTRY").unwrap();
    assert!((btc.round_qty(0.012345) - 0.0123).abs() < 1e-12);
    assert_eq!(btc.round_qty(0.00005), 0.0);
    assert_eq!(btc.round_qty(-1.0), 0.0);
    assert_eq!(btc.round_qty(f64::NAN), 0.0);
    let thyao = u.get("THYAO").unwrap();
    assert_eq!(thyao.round_qty(10.999), 10.0);
    let us100 = u.get("US100").unwrap();
    assert_eq!(us100.round_qty(0.35), 0.3);
    assert_eq!(us100.round_qty(0.3), 0.3);
}

#[test]
fn universe_rejects_unknown_proxy_and_duplicates() {
    let mut a = sample_universe().get("THYAO").unwrap().clone();
    a.hedge_proxy = Some(HedgeProxy {
        symbol: "NOPE".into(),
        beta: 1.0,
    });
    assert!(AssetUniverse::new("TRY", vec![a.clone()]).is_err());
    a.hedge_proxy = None;
    assert!(AssetUniverse::new("TRY", vec![a.clone(), a]).is_err());
}

fn bar(start: chrono::DateTime<chrono::Utc>, open: f64, close: f64) -> Bar {
    Bar {
        symbol: "X".into(),
        start,
        open,
        high: open.max(close),
        low: open.min(close),
        close,
        volume: 1.0,
    }
}

#[test]
fn price_at_never_looks_ahead() {
    let md = InMemoryMarketData::new();
    let t = t0();
    // Hourly bars: 10->11, 11->12, 12->13.
    for i in 0..3 {
        let o = 10.0 + i as f64;
        md.push_bar(bar(t + Duration::hours(i), o, o + 1.0));
    }
    assert_eq!(md.price_at("X", t - Duration::minutes(1)), None);
    // A lone bar of unknown length: only its open is known.
    assert_eq!(md.price_at("X", t + Duration::minutes(30)), Some(10.0));
    // Second bar in progress at 01:30: its open, not its (future) close.
    assert_eq!(md.price_at("X", t + Duration::minutes(90)), Some(11.0));
    // Exactly at the start of the third bar: open of the third bar.
    assert_eq!(md.price_at("X", t + Duration::hours(2)), Some(12.0));
    // After the third bar ended: its close.
    assert_eq!(md.price_at("X", t + Duration::hours(3)), Some(13.0));
    assert_eq!(md.price_at("X", t + Duration::days(1)), Some(13.0));
    assert_eq!(md.bars("X", t, t + Duration::hours(1)).len(), 2);
}

#[test]
fn price_at_handles_overnight_gaps() {
    let md = InMemoryMarketData::new();
    let t = t0();
    // Two hourly bars, an overnight gap, then the next morning's first bar.
    md.push_bar(bar(t, 10.0, 11.0));
    md.push_bar(bar(t + Duration::hours(1), 11.0, 12.0));
    md.push_bar(bar(t + Duration::hours(17), 15.0, 16.0));
    // Mid-morning bar in progress: the inferred length is one hour, not 16.
    assert_eq!(
        md.price_at("X", t + Duration::minutes(17 * 60 + 30)),
        Some(15.0)
    );
    assert_eq!(md.price_at("X", t + Duration::hours(18)), Some(16.0));
    // During the night the last bar of the evening has ended.
    assert_eq!(md.price_at("X", t + Duration::hours(5)), Some(12.0));
}

#[test]
fn to_base_converts_via_fx_quote() {
    let md = sample_market_data(t0());
    assert_eq!(to_base(&md, 100.0, "TRY", "TRY"), Some(100.0));
    assert_eq!(to_base(&md, 2.0, "USD", "TRY"), Some(86.0));
    assert_eq!(to_base(&md, 2.0, "EUR", "TRY"), None);
}

#[test]
fn sample_portfolio_is_consistent() {
    let p = sample_portfolio(t0());
    assert!((p.equity - 1_550_000.0).abs() < 1e-6);
    assert!((p.weight("BTCTRY") - 200_000.0 / 1_550_000.0).abs() < 1e-12);
    assert_eq!(p.quantity("ASELS"), 0.0);
}

#[test]
fn trace_keys_link_layers() {
    let at = t0();
    let item = raw_item("s", SourceKind::Social, "t", "b", at);
    let ev = sample_event(EventState::Rumor, at);
    let upd = EventUpdate {
        id: new_id(),
        at,
        event: ev.clone(),
        change: EventChange::New,
        trigger_item: item.clone(),
    };
    let k = PipelineMessage::EventUpdate(upd).trace_keys();
    assert_eq!(k.parents, vec![item.id]);
    assert_eq!(k.aliases, vec![ev.id]);
    let msg = PipelineMessage::Signal(sample_signal(
        "BTCTRY",
        Direction::Bearish,
        EventState::Rumor,
        0.7,
        at,
    ));
    assert_eq!(msg.kind(), "signal");
    let json = serde_json::to_string(&msg).unwrap();
    let back: PipelineMessage = serde_json::from_str(&json).unwrap();
    assert_eq!(back, msg);
}

#[test]
fn event_state_ladder() {
    assert!(EventState::Confirmed.at_least(EventState::Developing));
    assert!(!EventState::Rumor.at_least(EventState::Developing));
    assert!(!EventState::Debunked.at_least(EventState::Rumor));
}

#[tokio::test]
async fn canned_http_longest_prefix() {
    let h = CannedHttp::new();
    h.push("https://a.test/", HttpResponse::ok("short"));
    h.push("https://a.test/feed", HttpResponse::ok("long"));
    assert_eq!(
        h.get("https://a.test/feed?x=1", &[]).await.unwrap().body,
        "long"
    );
    assert_eq!(
        h.get("https://a.test/other", &[]).await.unwrap().body,
        "short"
    );
    assert_eq!(h.get("https://a.test/feed", &[]).await.unwrap().status, 404);
    assert!(h.get("https://b.test/", &[]).await.is_err());
    assert_eq!(h.requests().len(), 4);
}

#[test]
fn fixed_calendar_tefas_cutoff() {
    let c = FixedCalendar::with_closed(&[Venue::Bist]);
    assert!(!c.is_open(Venue::Bist, t0()));
    assert!(c.is_open(Venue::Crypto, t0()));
    assert_eq!(c.next_open(Venue::Bist, t0()), t0() + Duration::hours(12));
    let cut = c.order_cutoff(Venue::Tefas, t0()).unwrap();
    assert_eq!(cut, t0() + Duration::minutes(90));
}
