mod common;

use std::sync::Arc;

use at_core::{CannedHttp, SimClock};
use at_ingest::{build_feeds_with_env, build_sources_with_env, IngestConfig, SourceConfig};
use common::{no_env, World};

const EXAMPLE: &str = include_str!("../../../config/examples/ingest.toml");

const ENABLED_TG: &str = r#"
[[ingest.sources]]
type = "telegram_bot"
id = "tg"
token_env = "TG_TOKEN"
"#;

#[test]
fn missing_env_is_an_error_for_enabled_sources_only() {
    let w = World::new();
    let e = format!("{:#}", w.sources(ENABLED_TG, &no_env).err().unwrap());
    assert!(e.contains("TG_TOKEN") && e.contains("'tg'"), "{e}");

    // Empty counts as missing.
    assert!(w.sources(ENABLED_TG, &|_| Some("  ".into())).is_err());

    // Disabled: ignored, even though its env var is missing and its file would not exist.
    let disabled = format!("{ENABLED_TG}enabled = false\n");
    assert!(w.sources(&disabled, &no_env).unwrap().is_empty());
    assert!(
        w.sources(ENABLED_TG, &|n| (n == "TG_TOKEN").then(|| "t".to_string()))
            .unwrap()
            .len()
            == 1
    );
}

#[test]
fn optional_token_env_is_required_once_configured() {
    let w = World::new();
    let cfg = "[[ingest.sources]]\ntype = \"github_advisories\"\nid = \"g\"\ntoken_env = \"GH\"\n";
    assert!(w.sources(cfg, &no_env).is_err());
    assert!(w
        .sources(
            "[[ingest.sources]]\ntype = \"github_advisories\"\nid = \"g\"\n",
            &no_env
        )
        .is_ok());

    let feed = "[[ingest.feeds]]\ntype = \"json_ticker\"\nid = \"t\"\ntoken_env = \"K\"\nsymbols = [{symbol=\"A\", url=\"https://e.org\", price_pointer=\"/p\"}]\n";
    assert!(w.feeds(feed, &no_env).is_err());
    assert!(w.feeds(feed, &|_| Some("k".into())).is_ok());
}

#[test]
fn duplicate_enabled_ids_are_rejected_but_disabled_duplicates_are_fine() {
    let w = World::new();
    let one = "[[ingest.sources]]\ntype = \"rss\"\nid = \"a\"\nurl = \"https://e.org/1\"\n";
    let two = "[[ingest.sources]]\ntype = \"rss\"\nid = \"a\"\nurl = \"https://e.org/2\"\n";
    assert!(w.sources(&format!("{one}{two}"), &no_env).is_err());
    assert_eq!(
        w.sources(&format!("{one}{two}enabled = false\n"), &no_env)
            .unwrap()
            .len(),
        1
    );
    assert!(IngestConfig::from_toml_str(
        "[[ingest.sources]]\ntype = \"rss\"\nid = \"a:b\"\nurl = \"u\"\n"
    )
    .is_err());
    assert!(IngestConfig::from_toml_str(
        "[[ingest.sources]]\ntype = \"rss\"\nid = \"a\"\nurl = \"u\"\npoll_secs = 0\n"
    )
    .is_err());
}

#[test]
fn config_parsing_is_strict_and_accepts_bare_sections() {
    // Typos are caught rather than silently ignored.
    assert!(IngestConfig::from_toml_str(
        "[[ingest.sources]]\ntype = \"rss\"\nid = \"a\"\nurl = \"u\"\npol_secs = 5\n"
    )
    .is_err());
    assert!(
        IngestConfig::from_toml_str("[[ingest.sources]]\ntype = \"nope\"\nid = \"a\"\n").is_err()
    );
    assert!(IngestConfig::from_toml_str("[ingest]\nmax_bdy_chars = 5\n").is_err());
    // Bare document (no [ingest] table) works too, and defaults are safe.
    let cfg = IngestConfig::from_toml_str("max_body_chars = 100\n").unwrap();
    assert_eq!(cfg.max_body_chars, 100);
    assert_eq!(IngestConfig::default().max_body_chars, 4000);
    assert_eq!(IngestConfig::default().seen_capacity, 10_000);
    let cfg = IngestConfig::from_toml_str("").unwrap();
    assert!(cfg.sources.is_empty() && cfg.feeds.is_empty());
}

#[test]
fn example_config_parses_and_builds_with_defaults() {
    let cfg = IngestConfig::from_toml_str(EXAMPLE).expect("example parses");
    assert!(cfg.sources.len() >= 8 && cfg.feeds.len() == 3);
    let http = Arc::new(CannedHttp::new());
    let clock = Arc::new(SimClock::new(at_core::testkit::t0()));
    let sources = build_sources_with_env(&cfg, http.clone(), clock.clone(), &no_env).unwrap();
    let feeds = build_feeds_with_env(&cfg, http, clock, &no_env).unwrap();
    assert_eq!(
        sources.iter().map(|s| s.id()).collect::<Vec<_>>(),
        ["tcmb_press", "arxiv_crypto"]
    );
    assert_eq!(feeds.iter().map(|f| f.id()).collect::<Vec<_>>(), ["sim"]);
}

#[test]
fn every_example_entry_builds_when_enabled() {
    let all_on = EXAMPLE.replace("enabled = false", "enabled = true");
    let mut cfg = IngestConfig::from_toml_str(&all_on).unwrap();
    // File-backed replays need data files that the example only names.
    cfg.sources
        .retain(|s| !matches!(s, SourceConfig::ReplayJsonl(_)));
    cfg.feeds.retain(|f| f.id() != "replay_bars");
    let http = Arc::new(CannedHttp::new());
    let clock = Arc::new(SimClock::new(at_core::testkit::t0()));
    let env = |_: &str| Some("value".to_string());
    let sources = build_sources_with_env(&cfg, http.clone(), clock.clone(), &env).unwrap();
    let feeds = build_feeds_with_env(&cfg, http, clock, &env).unwrap();
    assert_eq!(sources.len(), 8);
    assert_eq!(feeds.len(), 2);
    // Without the secrets the enabled set cannot be built.
    let http = Arc::new(CannedHttp::new());
    let clock = Arc::new(SimClock::new(at_core::testkit::t0()));
    assert!(build_sources_with_env(&cfg, http, clock, &no_env).is_err());
}

#[test]
fn feed_needing_account_keys_is_skipped_or_refused() {
    let toml = |skip: bool| {
        format!(
            r#"[[feeds]]
type = "json_ticker"
id = "alpaca"
skip_without_secrets = {skip}
header_envs = {{ "APCA-API-KEY-ID" = "ALPACA_KEY_ID", "APCA-API-SECRET-KEY" = "ALPACA_SECRET_KEY" }}
symbols = [ {{ symbol = "US100", url = "https://data.alpaca.markets/v2/stocks/QQQ/snapshot?feed=iex", price_pointer = "/latestTrade/p" }} ]
"#
        )
    };
    let build = |skip: bool, env: &dyn Fn(&str) -> Option<String>| {
        let cfg = IngestConfig::from_toml_str(&toml(skip)).unwrap();
        let http = Arc::new(CannedHttp::new());
        let clock = Arc::new(SimClock::new(at_core::testkit::t0()));
        build_feeds_with_env(&cfg, http, clock, env)
    };
    // Keys missing: skipped with a warning when allowed, refused otherwise.
    assert!(build(true, &no_env).unwrap().is_empty());
    let e = format!("{:#}", build(false, &no_env).err().unwrap());
    assert!(
        e.contains("ALPACA_KEY_ID") || e.contains("ALPACA_SECRET_KEY"),
        "{e}"
    );
    // Only one of the two keys set still counts as missing.
    let half = |v: &str| (v == "ALPACA_KEY_ID").then(|| "k".to_string());
    assert!(build(true, &half).unwrap().is_empty());
    // Both set: built.
    let both = |_: &str| Some("v".to_string());
    assert_eq!(build(true, &both).unwrap().len(), 1);
}
