mod common;

use at_core::testkit::t0;
use at_core::{Clock, HttpResponse, InMemoryMarketData, MarketData, MarketFeed};
use at_ingest::{IngestConfig, IngestRuntime, QuoteTime, ReplayCsvFeed};
use chrono::Duration;
use common::{fixture_path, World};

fn replay_csv_cfg(extra: &str) -> String {
    format!(
        "[[ingest.feeds]]\ntype = \"replay_csv\"\nid = \"bars\"\npath = \"{}\"\n{extra}",
        fixture_path("bars.csv")
    )
}

fn csv_feed(w: &World, csv: &str, mode: QuoteTime, bar_secs: Option<u64>) -> ReplayCsvFeed {
    let rt = IngestRuntime::new(w.http.clone(), w.clock.clone(), &IngestConfig::default());
    ReplayCsvFeed::from_csv("csv", 1, csv, 0.0, mode, bar_secs, &rt).unwrap()
}

fn at(h: u32, m: u32) -> chrono::DateTime<chrono::Utc> {
    t0() + Duration::hours(i64::from(h)) + Duration::minutes(i64::from(m)) - Duration::hours(9)
}

#[tokio::test]
async fn replay_csv_releases_bars_only_after_they_end_and_quotes_open_meanwhile() {
    let w = World::new();
    let md = InMemoryMarketData::new();
    let feed = w.feed(&replay_csv_cfg(""));
    let day = |m: i64| t0() + Duration::minutes(m);

    // Before the first bar starts: nothing at all.
    w.clock.set(day(-1));
    assert_eq!(feed.poll(&md).await.unwrap(), 0);
    assert!(md.quote("BTCTRY").is_none());

    // 09:00 and 09:05: the 09:00 bars (10 min long, inferred) are in progress. No bar is
    // visible; the quote is the OPEN, with the configured 5 bp half spread.
    for m in [0, 5] {
        w.clock.set(day(m));
        assert_eq!(feed.poll(&md).await.unwrap(), 2, "two quotes, no bars");
        assert!(md.bars("THYAO", day(-60), day(60)).is_empty());
        let q = md.quote("THYAO").unwrap();
        assert_eq!(q.last, 300.0, "open, not the 301 close");
        assert!((q.bid.unwrap() - 300.0 * (1.0 - 0.0005)).abs() < 1e-9);
        assert!((q.ask.unwrap() - 300.0 * (1.0 + 0.0005)).abs() < 1e-9);
        assert_eq!(q.at, day(m));
    }

    // 09:10: the 09:00 bars have ended → released (2 bars), quotes show the next bar's open.
    w.clock.set(day(10));
    assert_eq!(feed.poll(&md).await.unwrap(), 4);
    assert_eq!(md.bars("THYAO", day(-60), day(60)).len(), 1);
    assert_eq!(
        md.quote("THYAO").unwrap().last,
        301.0,
        "open of the 09:10 bar"
    );
    assert_eq!(md.quote("BTCTRY").unwrap().last, 4_005_000.0);

    // Same instant again: nothing released twice, quotes only re-stamped.
    assert_eq!(feed.poll(&md).await.unwrap(), 2);
    assert_eq!(md.bars("THYAO", day(-60), day(60)).len(), 1);

    // 09:20: last bars ended; quote = last close.
    w.clock.set(day(20));
    assert_eq!(feed.poll(&md).await.unwrap(), 4);
    assert_eq!(md.bars("BTCTRY", day(-60), day(60)).len(), 2);
    assert_eq!(md.quote("THYAO").unwrap().last, 302.0);
    assert_eq!(md.quote("THYAO").unwrap().at, day(20));
}

#[tokio::test]
async fn replay_csv_hourly_bar_is_invisible_until_it_ends() {
    let w = World::new();
    let md = InMemoryMarketData::new();
    let csv =
        "X,2026-03-11T07:00:00Z,100,201,99,200,10\nX,2026-03-11T08:00:00Z,200,205,199,204,10\n";
    let feed = csv_feed(&w, csv, QuoteTime::Poll, None);
    assert_eq!(feed.bar_duration("X"), Some(Duration::hours(1)));
    w.clock.set(at(7, 30));
    feed.poll(&md).await.unwrap();
    assert_eq!(
        md.quote("X").unwrap().last,
        100.0,
        "quote shows the open at 07:30"
    );
    assert!(md.bars("X", at(0, 0), at(23, 0)).is_empty());
    assert!(md.price_at("X", at(7, 30)).is_none());
    w.clock.set(at(8, 0));
    feed.poll(&md).await.unwrap();
    assert_eq!(md.bars("X", at(0, 0), at(23, 0)).len(), 1);
    assert_eq!(
        md.quote("X").unwrap().last,
        200.0,
        "08:00: 07:00 bar ended; quote = 08:00 bar's open"
    );
}

#[tokio::test]
async fn replay_csv_no_quote_or_bar_ever_exceeds_now_information() {
    let w = World::new();
    let md = InMemoryMarketData::new();
    // Scripted jump: 100 -> 200 inside the first hour; 200 -> 50 in the second.
    let csv = "X,2026-03-11T07:00:00Z,100,200,100,200,1\nX,2026-03-11T08:00:00Z,200,200,50,50,1\nX,2026-03-11T09:00:00Z,50,50,50,50,1\n";
    let feed = csv_feed(&w, csv, QuoteTime::Poll, None);
    let mut t = at(7, 0);
    while t <= at(10, 0) {
        w.clock.set(t);
        feed.poll(&md).await.unwrap();
        let q = md.quote("X").unwrap().last;
        let expected = if t < at(8, 0) {
            100.0
        } else if t < at(9, 0) {
            200.0
        } else {
            50.0
        };
        assert_eq!(q, expected, "at {t} quote {q} leaks the future");
        for b in md.bars("X", at(0, 0), at(23, 0)) {
            assert!(
                b.start + Duration::hours(1) <= t,
                "bar {} visible too early at {t}",
                b.start
            );
        }
        t += Duration::minutes(5);
    }
}

#[tokio::test]
async fn replay_csv_infers_minimum_gap_across_overnight_gap_and_honours_explicit_bar_secs() {
    let w = World::new();
    let md = InMemoryMarketData::new();
    let csv = "X,2026-03-11T10:00:00Z,10,11,10,11,1\nX,2026-03-11T11:00:00Z,11,12,11,12,1\nX,2026-03-11T12:00:00Z,12,13,12,13,1\nX,2026-03-12T10:00:00Z,20,21,20,21,1\nY,2026-03-11T10:00:00Z,5,5,5,5,1\n";
    let feed = csv_feed(&w, csv, QuoteTime::Poll, None);
    assert_eq!(
        feed.bar_duration("X"),
        Some(Duration::hours(1)),
        "minimum gap, not the overnight gap"
    );
    assert_eq!(
        feed.bar_duration("Y"),
        Some(Duration::hours(1)),
        "single bar falls back to 3600 s"
    );
    // Overnight: the 12:00 bar ended long ago, its close is the quote until 10:00 next day.
    w.clock
        .set(at(0, 0) + Duration::days(1) + Duration::hours(2));
    feed.poll(&md).await.unwrap();
    assert_eq!(md.quote("X").unwrap().last, 13.0);
    assert_eq!(
        md.bars("X", at(0, 0), at(0, 0) + Duration::days(2)).len(),
        3
    );

    let w2 = World::new();
    let md2 = InMemoryMarketData::new();
    let feed2 = csv_feed(
        &w2,
        "X,2026-03-11T07:00:00Z,100,201,99,200,10\nX,2026-03-11T08:00:00Z,200,205,199,204,10\n",
        QuoteTime::Poll,
        Some(1800),
    );
    w2.clock.set(at(7, 30));
    feed2.poll(&md2).await.unwrap();
    assert_eq!(
        md2.bars("X", at(0, 0), at(23, 0)).len(),
        1,
        "explicit 30 min bars: released at 07:30"
    );
    assert_eq!(md2.quote("X").unwrap().last, 200.0);
}

#[tokio::test]
async fn replay_csv_bar_end_quote_time_stamps_with_information_time_and_skips_unchanged() {
    let w = World::new();
    let md = InMemoryMarketData::new();
    let csv =
        "X,2026-03-11T07:00:00Z,100,201,99,200,10\nX,2026-03-11T08:00:00Z,200,205,199,204,10\n";
    let feed = csv_feed(&w, csv, QuoteTime::BarEnd, None);
    w.clock.set(at(7, 30));
    assert_eq!(feed.poll(&md).await.unwrap(), 1);
    assert_eq!(
        md.quote("X").unwrap().at,
        at(7, 0),
        "open known since the bar start"
    );
    assert_eq!(
        feed.poll(&md).await.unwrap(),
        0,
        "unchanged quote is not rewritten"
    );
    w.clock.set(at(10, 0));
    assert_eq!(feed.poll(&md).await.unwrap(), 3, "2 bars + quote");
    let q = md.quote("X").unwrap();
    assert_eq!(
        (q.last, q.at),
        (204.0, at(9, 0)),
        "close stamped with the bar end"
    );
}

#[test]
fn replay_csv_rejects_bad_rows_with_line_numbers() {
    let w = World::new();
    let toml = format!(
        "[[ingest.feeds]]\ntype = \"replay_csv\"\nid = \"b\"\npath = \"{}\"\n",
        fixture_path("bars_bad.csv")
    );
    let e = format!("{:#}", w.feeds(&toml, &common::no_env).err().unwrap());
    assert!(e.contains("line 2") && e.contains("OHLC"), "{e}");
}

// ---------------------------------------------------------------- simulated

const SIM: &str = r#"
[[ingest.feeds]]
type = "simulated"
id = "sim"
poll_secs = 60
seed = 7
history_bars = 5
symbols = [
  { symbol = "BTCTRY", start_price = 4000000.0, vol = 0.6 },
  { symbol = "THYAO", start_price = 300.0, vol = 0.3 },
]
"#;

fn closes(md: &InMemoryMarketData, sym: &str) -> Vec<f64> {
    md.bars(sym, t0() - Duration::days(1), t0() + Duration::days(1))
        .iter()
        .map(|b| b.close)
        .collect()
}

#[tokio::test]
async fn simulated_is_deterministic_and_generates_history_then_one_bar_per_interval() {
    let (a, b) = (World::new(), World::new());
    let (md_a, md_b) = (InMemoryMarketData::new(), InMemoryMarketData::new());
    let (fa, fb) = (a.feed(SIM), b.feed(SIM));

    // First poll: the 5 history bars (all ended), per symbol; the in-progress bar is not
    // released. Plus one quote each.
    assert_eq!(fa.poll(&md_a).await.unwrap(), 2 * 5 + 2);
    fb.poll(&md_b).await.unwrap();
    assert_eq!(closes(&md_a, "BTCTRY"), closes(&md_b, "BTCTRY"));
    assert_eq!(closes(&md_a, "BTCTRY").len(), 5);

    // Same instant: no new bar.
    assert_eq!(fa.poll(&md_a).await.unwrap(), 2);
    assert_eq!(closes(&md_a, "BTCTRY").len(), 5);

    // Three more intervals: three more bars per symbol, still identical for both feeds.
    a.clock.advance(Duration::minutes(3));
    b.clock.advance(Duration::minutes(3));
    fa.poll(&md_a).await.unwrap();
    fb.poll(&md_b).await.unwrap();
    assert_eq!(closes(&md_a, "THYAO").len(), 8);
    assert_eq!(closes(&md_a, "THYAO"), closes(&md_b, "THYAO"));

    // Bars are chained and well-formed; the quote is the last close with a spread.
    let bars = md_a.bars("THYAO", t0() - Duration::days(1), t0() + Duration::days(1));
    for pair in bars.windows(2) {
        assert_eq!(pair[1].open, pair[0].close);
        assert_eq!((pair[1].start - pair[0].start).num_seconds(), 60);
    }
    for bar in &bars {
        assert!(
            bar.start + Duration::seconds(60) <= a.clock.now(),
            "released before it ended"
        );
        assert!(
            bar.low <= bar.open.min(bar.close)
                && bar.high >= bar.open.max(bar.close)
                && bar.low > 0.0
        );
    }
    let q = md_a.quote("THYAO").unwrap();
    assert_eq!(q.last, bars.last().unwrap().close);
    assert!(q.bid.unwrap() < q.last && q.last < q.ask.unwrap());
}

#[tokio::test]
async fn simulated_seed_and_symbol_set_behave() {
    let w = World::new();
    let other_seed = w.feed(&SIM.replace("seed = 7", "seed = 8"));
    let only_thy = w.feed(&SIM.replace(
        "  { symbol = \"BTCTRY\", start_price = 4000000.0, vol = 0.6 },\n",
        "",
    ));
    let base = w.feed(SIM);
    let (m1, m2, m3) = (
        InMemoryMarketData::new(),
        InMemoryMarketData::new(),
        InMemoryMarketData::new(),
    );
    base.poll(&m1).await.unwrap();
    other_seed.poll(&m2).await.unwrap();
    only_thy.poll(&m3).await.unwrap();
    assert_ne!(
        closes(&m1, "THYAO"),
        closes(&m2, "THYAO"),
        "different seed, different path"
    );
    assert_eq!(
        closes(&m1, "THYAO"),
        closes(&m3, "THYAO"),
        "removing another symbol does not perturb this one"
    );
}

#[tokio::test]
async fn simulated_zero_vol_zero_drift_is_flat() {
    let w = World::new();
    let md = InMemoryMarketData::new();
    let feed = w.feed(
        "[[ingest.feeds]]\ntype = \"simulated\"\nid = \"s\"\nhistory_bars = 3\nsymbols = [{ symbol = \"X\", start_price = 10.0, vol = 0.0 }]\n",
    );
    feed.poll(&md).await.unwrap();
    assert!(closes(&md, "X").iter().all(|c| (*c - 10.0).abs() < 1e-12));
}

#[test]
fn simulated_validates_config() {
    let w = World::new();
    for bad in [
        "symbols = []",
        "symbols = [{ symbol = \"X\", start_price = 0.0 }]",
        "symbols = [{ symbol = \"X\", start_price = 1.0, vol = -1.0 }]",
        "symbols = [{ symbol = \"X\", start_price = 1.0 }, { symbol = \"X\", start_price = 2.0 }]",
    ] {
        let toml = format!("[[ingest.feeds]]\ntype = \"simulated\"\nid = \"s\"\n{bad}\n");
        assert!(w.feeds(&toml, &common::no_env).is_err(), "{bad}");
    }
}

// ---------------------------------------------------------------- json_ticker

const TICKER: &str = r#"
[[ingest.feeds]]
type = "json_ticker"
id = "ex"
poll_secs = 10
bar_secs = 60
token_env = "EX_KEY"
auth_header = "X-Api-Key"
auth_prefix = ""
symbols = [
  { symbol = "BTCTRY", url = "https://example.org/t/btc", price_pointer = "/result/last", bid_pointer = "/result/bid", ask_pointer = "/result/ask", volume_pointer = "/result/vol", time_pointer = "/result/ts", time_format = "unix_seconds" },
  { symbol = "ETHTRY", url = "https://example.org/t/eth", price_pointer = "/price", bid_pointer = "/bid", ask_pointer = "/ask" },
]
"#;

#[tokio::test]
async fn json_ticker_writes_quotes_and_aggregates_bars_per_bucket() {
    let w = World::new();
    w.push("https://example.org/t/btc", "ticker_btc_1.json");
    w.push("https://example.org/t/eth", "ticker_eth.json");
    w.push("https://example.org/t/btc", "ticker_btc_2.json");
    w.push("https://example.org/t/eth", "ticker_eth.json");
    let md = InMemoryMarketData::new();
    let feed = w.feed(TICKER);
    assert_eq!(feed.poll_interval().as_secs(), 10);

    assert_eq!(feed.poll(&md).await.unwrap(), 4);
    let q = md.quote("BTCTRY").unwrap();
    assert_eq!(
        (q.last, q.bid, q.ask),
        (4_000_000.0, Some(3_999_000.0), Some(4_001_000.0))
    );
    assert_eq!(q.at, t0(), "exchange timestamp wins");
    let eth = md.quote("ETHTRY").unwrap();
    assert_eq!((eth.bid, eth.ask), (None, None), "crossed book is ignored");
    assert_eq!(eth.at, t0(), "no time pointer: clock time");

    // Second poll in the same 60 s bucket: one bar, open kept, close/high updated.
    w.clock.advance(Duration::seconds(10));
    feed.poll(&md).await.unwrap();
    let bars = md.bars(
        "BTCTRY",
        t0() - Duration::hours(1),
        t0() + Duration::hours(1),
    );
    assert_eq!(bars.len(), 1);
    assert_eq!(
        (bars[0].open, bars[0].high, bars[0].low, bars[0].close),
        (4_000_000.0, 4_012_000.5, 4_000_000.0, 4_012_000.5)
    );
    assert_eq!(bars[0].volume, 12.9);

    let req = &w.http.requests()[0];
    assert!(req
        .headers
        .contains(&("X-Api-Key".to_string(), "secret-token".to_string())));
}

#[tokio::test]
async fn json_ticker_tolerates_partial_failure_but_not_total_failure() {
    let w = World::new();
    w.push("https://example.org/t/btc", "ticker_btc_1.json");
    w.http.push(
        "https://example.org/t/eth",
        HttpResponse {
            status: 500,
            body: "boom".into(),
            headers: Default::default(),
        },
    );
    // Second round: both bad (no positive price, then garbage).
    w.http.push(
        "https://example.org/t/btc",
        HttpResponse::ok(r#"{"result": {"last": "-1"}}"#),
    );
    w.http
        .push("https://example.org/t/eth", HttpResponse::ok("<html>"));
    let md = InMemoryMarketData::new();
    let feed = w.feed(TICKER);

    assert_eq!(
        feed.poll(&md).await.unwrap(),
        2,
        "one symbol failed, the other counted"
    );
    assert!(
        md.quote("ETHTRY").is_none(),
        "no quote is invented for a failed symbol"
    );

    let e = format!("{:#}", feed.poll(&md).await.unwrap_err());
    assert!(e.contains("all 2 symbols failed"), "{e}");
    assert_eq!(
        md.quote("BTCTRY").unwrap().last,
        4_000_000.0,
        "last good quote is untouched"
    );
}

/// Responses recorded from the real BtcTurk and Binance TR public endpoints (2026-12-19).
mod real_exchange_responses {
    use std::sync::Arc;

    use at_core::{CannedHttp, HttpResponse, InMemoryMarketData, MarketData, MarketFeed, SimClock};
    use at_ingest::{config::JsonTickerConfig, IngestRuntime, JsonTickerFeed};

    fn feed(toml_symbols: &str, http: Arc<CannedHttp>) -> JsonTickerFeed {
        let cfg: JsonTickerConfig =
            toml::from_str(&format!("id = \"t\"\npoll_secs = 10\n{toml_symbols}")).unwrap();
        let clock = Arc::new(SimClock::new(at_core::testkit::t0()));
        let rt = IngestRuntime::new(http, clock, &at_ingest::IngestConfig::default());
        JsonTickerFeed::new(&cfg, None, &rt).unwrap()
    }

    #[tokio::test]
    async fn btcturk_ticker_and_gold_scaling() {
        let body = include_str!("fixtures/btcturk_ticker_btctry_real.json");
        let http = Arc::new(CannedHttp::new());
        http.push(
            "https://api.btcturk.com/api/v2/ticker?pairSymbol=BTCTRY",
            HttpResponse::ok(body),
        );
        http.push(
            "https://api.btcturk.com/api/v2/ticker?pairSymbol=PAXGTRY",
            HttpResponse::ok(body),
        );
        let f = feed(
            r#"symbols = [
  { symbol = "BTCTRY", url = "https://api.btcturk.com/api/v2/ticker?pairSymbol=BTCTRY", price_pointer = "/data/0/last", bid_pointer = "/data/0/bid", ask_pointer = "/data/0/ask" },
  { symbol = "XAUTRY_G", url = "https://api.btcturk.com/api/v2/ticker?pairSymbol=PAXGTRY", price_pointer = "/data/0/last", bid_pointer = "/data/0/bid", ask_pointer = "/data/0/ask", scale = 0.0321507466 },
]"#,
            http,
        );
        let md = InMemoryMarketData::new();
        f.poll(&md).await.unwrap();
        let q = md.quote("BTCTRY").unwrap();
        assert_eq!(q.last, 2399603.0);
        assert_eq!(q.bid, Some(2398698.0));
        assert_eq!(q.ask, Some(2399603.0));
        let g = md.quote("XAUTRY_G").unwrap();
        assert!((g.last - 2399603.0 * 0.0321507466).abs() < 1e-6);
    }

    #[tokio::test]
    async fn binance_tr_book_ticker_string_prices() {
        let http = Arc::new(CannedHttp::new());
        http.push(
            "https://api.binance.me/api/v3/ticker/bookTicker?symbol=BTCTRY",
            HttpResponse::ok(include_str!(
                "fixtures/binancetr_bookticker_btctry_real.json"
            )),
        );
        let f = feed(
            r#"symbols = [
  { symbol = "BTCTRY", url = "https://api.binance.me/api/v3/ticker/bookTicker?symbol=BTCTRY", price_pointer = "/bidPrice", bid_pointer = "/bidPrice", ask_pointer = "/askPrice" },
]"#,
            http,
        );
        let md = InMemoryMarketData::new();
        f.poll(&md).await.unwrap();
        let q = md.quote("BTCTRY").unwrap();
        assert_eq!(q.bid, Some(2398771.0));
        assert_eq!(q.ask, Some(2398950.0));
    }

    /// Alpaca's documented single-symbol snapshot shape (IEX feed); secrets come from env vars.
    #[tokio::test]
    async fn alpaca_snapshot_with_secret_headers() {
        let body = include_str!("fixtures/alpaca_snapshot_qqq_shape.json");
        let http = Arc::new(CannedHttp::new());
        let url = "https://data.alpaca.markets/v2/stocks/QQQ/snapshot?feed=iex";
        http.push(url, HttpResponse::ok(body));
        let cfg: at_ingest::config::JsonTickerConfig = toml::from_str(&format!(
            r#"id = "alpaca"
header_envs = {{ "APCA-API-KEY-ID" = "ALPACA_KEY_ID", "APCA-API-SECRET-KEY" = "ALPACA_SECRET_KEY" }}
symbols = [
  {{ symbol = "US100", url = "{url}", price_pointer = "/latestTrade/p", bid_pointer = "/latestQuote/bp", ask_pointer = "/latestQuote/ap", time_pointer = "/latestTrade/t" }},
]"#
        ))
        .unwrap();
        let now = chrono::DateTime::parse_from_rfc3339("2026-03-11T15:05:03Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        let clock = Arc::new(SimClock::new(now));
        let rt = IngestRuntime::new(http.clone(), clock, &at_ingest::IngestConfig::default());
        let f = at_ingest::JsonTickerFeed::with_secret_headers(
            &cfg,
            None,
            vec![
                ("APCA-API-KEY-ID".into(), "key-123".into()),
                ("APCA-API-SECRET-KEY".into(), "secret-456".into()),
            ],
            &rt,
        )
        .unwrap();
        let md = InMemoryMarketData::new();
        f.poll(&md).await.unwrap();
        let q = md.quote("US100").unwrap();
        assert_eq!(q.last, 512.34);
        assert_eq!((q.bid, q.ask), (Some(512.33), Some(512.36)));
        assert_eq!(q.at.to_rfc3339(), "2026-03-11T15:04:59.123456789+00:00");
        let sent = &http.requests()[0];
        let has = |k: &str, v: &str| sent.headers.iter().any(|(a, b)| a == k && b == v);
        assert!(has("APCA-API-KEY-ID", "key-123") && has("APCA-API-SECRET-KEY", "secret-456"));
    }

    /// Yahoo's chart endpoint shape for a 15-minute-delayed BIST stock: the quote and its bar are
    /// stamped with the real trade time, not the poll time.
    #[tokio::test]
    async fn yahoo_delayed_quote_keeps_its_trade_time() {
        let body = include_str!("fixtures/yahoo_chart_thyao_shape.json");
        let http = Arc::new(CannedHttp::new());
        let url = "https://query1.finance.yahoo.com/v8/finance/chart/THYAO.IS?interval=1m&range=1d";
        http.push(url, HttpResponse::ok(body));
        let cfg: at_ingest::config::JsonTickerConfig = toml::from_str(&format!(
            r#"id = "bist_delayed"
poll_secs = 60
symbols = [
  {{ symbol = "THYAO", url = "{url}", price_pointer = "/chart/result/0/meta/regularMarketPrice", time_pointer = "/chart/result/0/meta/regularMarketTime", time_format = "unix_seconds" }},
]"#
        ))
        .unwrap();
        let trade = chrono::DateTime::from_timestamp(1_773_237_600, 0).unwrap();
        let clock = Arc::new(SimClock::new(trade + chrono::Duration::minutes(15)));
        let rt = IngestRuntime::new(http, clock, &at_ingest::IngestConfig::default());
        let f = at_ingest::JsonTickerFeed::new(&cfg, None, &rt).unwrap();
        let md = InMemoryMarketData::new();
        f.poll(&md).await.unwrap();
        let q = md.quote("THYAO").unwrap();
        assert_eq!(q.last, 296.25);
        assert_eq!(q.at, trade, "delayed quote keeps the trade time");
        let bar = md.bars(
            "THYAO",
            trade - chrono::Duration::hours(1),
            trade + chrono::Duration::hours(1),
        );
        assert_eq!(bar.len(), 1);
        assert!(bar[0].start <= trade && trade - bar[0].start < chrono::Duration::seconds(60));
    }
}
