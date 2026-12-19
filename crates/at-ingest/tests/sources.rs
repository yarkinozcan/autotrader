mod common;

use at_core::{HttpResponse, SourceKind};
use chrono::Duration;
use common::{fixture, fixture_path, no_env, World};

// ---------------------------------------------------------------- rss

const RSS: &str = r#"
[[ingest.sources]]
type = "rss"
id = "tcmb_press"
source_kind = "official"
poll_secs = 120
url = "https://example.org/tcmb.xml"
lang = "tr"
"#;

#[tokio::test]
async fn rss_normalises_orders_and_stamps_with_injected_clock() {
    let w = World::new();
    w.push("https://example.org/tcmb.xml", "rss_tcmb.xml");
    let src = w.source(RSS);
    assert_eq!(src.id(), "tcmb_press");
    assert_eq!(src.poll_interval().as_secs(), 120);

    let items = src.poll().await.unwrap();
    assert_eq!(items.len(), 2);
    // Oldest first, regardless of feed order.
    assert_eq!(items[0].title, "Ödemeler Dengesi");
    assert_eq!(items[1].title, "Politika Faizi Hakkında Duyuru");
    // Entities decoded once, tags and script removed, Turkish characters preserved.
    assert_eq!(items[0].body, "Cari işlemler hesabı açık verdi.");
    assert_eq!(
        items[1].body,
        "Kurul, politika faizini yüzde 45'te sabit tutmaya karar verdi. İstanbul’da toplanan PPK; enflasyon & kur görünümünü değerlendirdi."
    );
    for i in &items {
        assert_eq!(i.source_id, "tcmb_press");
        assert_eq!(i.source_kind, SourceKind::Official);
        assert_eq!(i.received_at, at_core::testkit::t0());
        assert_eq!(i.lang.as_deref(), Some("tr"));
        assert!(i.published_at.is_some());
    }
    assert_eq!(
        items[1].published_at.unwrap().to_rfc3339(),
        "2026-03-11T05:30:00+00:00"
    );
    assert_eq!(
        items[1].url.as_deref(),
        Some("https://example.org/tcmb/duyuru-1")
    );
}

#[tokio::test]
async fn rss_never_returns_the_same_item_twice() {
    let w = World::new();
    w.push("https://example.org/tcmb.xml", "rss_tcmb.xml");
    w.push("https://example.org/tcmb.xml", "rss_tcmb.xml");
    w.push("https://example.org/tcmb.xml", "rss_second.xml");
    let src = w.source(RSS);
    assert_eq!(src.poll().await.unwrap().len(), 2);
    assert!(
        src.poll().await.unwrap().is_empty(),
        "identical refetch yields nothing"
    );
    let third = src.poll().await.unwrap();
    assert_eq!(third.len(), 1);
    assert_eq!(third[0].title, "Yeni Duyuru");
}

#[tokio::test]
async fn rss_http_error_and_garbage_are_errors_not_empty_results() {
    let w = World::new();
    w.http.push(
        "https://example.org/tcmb.xml",
        HttpResponse {
            status: 503,
            body: "down".into(),
            headers: Default::default(),
        },
    );
    w.http.push(
        "https://example.org/tcmb.xml",
        HttpResponse::ok("<html>not a feed</html>"),
    );
    let src = w.source(RSS);
    let e = src.poll().await.unwrap_err().to_string();
    assert!(e.contains("503"), "{e}");
    assert!(src.poll().await.is_err());
}

#[tokio::test]
async fn body_is_capped_at_max_body_chars() {
    let w = World::new();
    w.push("https://example.org/tcmb.xml", "rss_tcmb.xml");
    let cfg = format!("[ingest]\nmax_body_chars = 10\n{RSS}");
    let src = w.source(&cfg);
    let items = src.poll().await.unwrap();
    assert!(
        items.iter().all(|i| i.body.chars().count() <= 10),
        "{:?}",
        items.iter().map(|i| &i.body).collect::<Vec<_>>()
    );
    assert_eq!(items[0].body, "Cari işlem");
}

#[tokio::test]
async fn max_item_age_drops_stale_items_but_remembers_them() {
    let w = World::new();
    w.push("https://example.org/tcmb.xml", "rss_tcmb.xml");
    // t0 = 2026-03-11 09:00Z. Item 2 is from 2026-03-10 07:00Z (26 h old), item 1 from 05:30Z today.
    let src = w.source(&format!("[ingest]\nmax_item_age_secs = 86400\n{RSS}"));
    let items = src.poll().await.unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].title, "Politika Faizi Hakkında Duyuru");
}

// ---------------------------------------------------------------- arxiv

const ARXIV: &str = r#"
[[ingest.sources]]
type = "arxiv"
id = "arxiv_crypto"
search_query = "cat:cs.CR AND (all:ECDSA OR all:Shor)"
max_results = 10
"#;

#[tokio::test]
async fn arxiv_builds_query_url_and_maps_entries_as_research() {
    let w = World::new();
    w.push("http://export.arxiv.org/api/query", "arxiv.atom");
    let src = w.source(ARXIV);
    let items = src.poll().await.unwrap();

    let url = w.http.requests()[0].url.clone();
    assert_eq!(
        url,
        "http://export.arxiv.org/api/query?search_query=cat%3Acs.CR%20AND%20%28all%3AECDSA%20OR%20all%3AShor%29&sortBy=submittedDate&sortOrder=descending&max_results=10"
    );
    assert_eq!(items.len(), 2);
    assert_eq!(items[0].title, "Post-quantum Signatures in Practice");
    assert_eq!(
        items[1].title,
        "Breaking ECDSA with a Shor-style Circuit Using Fewer Qubits"
    );
    assert_eq!(items[1].author.as_deref(), Some("Ada Example et al."));
    assert_eq!(items[0].author.as_deref(), Some("Solo Author"));
    assert!(items[1].body.starts_with(
        "We present a resource estimate for attacking secp256k1 ECDSA signatures with fewer"
    ));
    assert_eq!(items[1].source_kind, SourceKind::Research);
    assert_eq!(items[1].lang.as_deref(), Some("en"));
    assert_eq!(
        items[1].metadata.get("categories").map(String::as_str),
        Some("quant-ph,cs.CR")
    );
}

#[tokio::test]
async fn arxiv_revision_of_a_seen_paper_is_not_a_new_item() {
    let w = World::new();
    w.push("http://export.arxiv.org/api/query", "arxiv.atom");
    w.push("http://export.arxiv.org/api/query", "arxiv_revised.atom");
    let src = w.source(ARXIV);
    assert_eq!(src.poll().await.unwrap().len(), 2);
    assert!(src.poll().await.unwrap().is_empty());
}

// ---------------------------------------------------------------- github

const GH: &str = r#"
[[ingest.sources]]
type = "github_advisories"
id = "gh_adv"
ecosystems = ["Rust"]
keywords = ["ecdsa", "signature"]
token_env = "GH_TOKEN"
"#;

#[tokio::test]
async fn github_filters_by_ecosystem_and_keyword_and_sends_token() {
    let w = World::new();
    w.push(
        "https://api.github.com/advisories",
        "github_advisories.json",
    );
    let src = w.source(GH);
    let items = src.poll().await.unwrap();
    assert_eq!(items.len(), 1);
    let i = &items[0];
    assert_eq!(i.title, "ECDSA signature malleability in k256 verification");
    assert_eq!(i.body, "A flaw in k256 allows & malleable signatures.");
    assert_eq!(i.source_kind, SourceKind::Research);
    assert_eq!(i.metadata.get("severity").map(String::as_str), Some("high"));
    assert_eq!(
        i.metadata.get("cve_id").map(String::as_str),
        Some("CVE-2026-0001")
    );
    assert_eq!(
        i.url.as_deref(),
        Some("https://github.com/advisories/GHSA-aaaa-bbbb-cccc")
    );

    let req = &w.http.requests()[0];
    assert_eq!(req.url, "https://api.github.com/advisories?per_page=30");
    assert!(req.headers.contains(&(
        "Authorization".to_string(),
        "Bearer secret-token".to_string()
    )));
    assert!(req.headers.iter().any(|(k, _)| k == "X-GitHub-Api-Version"));
}

#[tokio::test]
async fn github_without_filters_returns_everything_once() {
    let w = World::new();
    w.push(
        "https://api.github.com/advisories",
        "github_advisories.json",
    );
    w.push(
        "https://api.github.com/advisories",
        "github_advisories.json",
    );
    let src = w.source("[[ingest.sources]]\ntype = \"github_advisories\"\nid = \"gh\"\n");
    assert_eq!(src.poll().await.unwrap().len(), 3);
    assert!(src.poll().await.unwrap().is_empty());
    let req = &w.http.requests()[0];
    assert!(
        !req.headers.iter().any(|(k, _)| k == "Authorization"),
        "no token configured"
    );
}

// ---------------------------------------------------------------- json_api

const KAP: &str = r#"
[[ingest.sources]]
type = "json_api"
id = "kap_example"
source_kind = "official"
url = "https://example.org/api/disclosures"
token_env = "KAP_TOKEN"
auth_header = "X-Api-Token"
auth_prefix = ""
items_pointer = "/data/disclosures"
id_pointer = "/id"
title_pointer = "/headline"
body_pointer = "/text"
time_pointer = "/published"
url_pointer = "/link"
author_pointer = "/company/code"
lang = "tr"
"#;

#[tokio::test]
async fn json_api_maps_fields_by_pointer() {
    let w = World::new();
    w.push("https://example.org/api/disclosures", "json_api_kap.json");
    w.push("https://example.org/api/disclosures", "json_api_kap.json");
    let src = w.source(KAP);
    let items = src.poll().await.unwrap();
    assert_eq!(items.len(), 2, "the item without a title is skipped");
    assert_eq!(items[0].title, "Özel Durum Açıklaması (Genel)");
    assert_eq!(
        items[0].body,
        "Şirketimiz bedelsiz sermaye artırımı kararı almıştır."
    );
    assert_eq!(items[0].author.as_deref(), Some("THYAO"));
    assert_eq!(items[0].url.as_deref(), Some("https://example.org/d/1001"));
    assert_eq!(
        items[0].published_at.unwrap().to_rfc3339(),
        "2026-03-11T06:15:00+00:00"
    );
    assert_eq!(items[0].source_kind, SourceKind::Official);
    assert_eq!(items[0].source_id, "kap_example");
    let req = &w.http.requests()[0];
    assert!(req
        .headers
        .contains(&("X-Api-Token".to_string(), "secret-token".to_string())));
    assert!(
        src.poll().await.unwrap().is_empty(),
        "same ids are not re-emitted"
    );
}

#[tokio::test]
async fn json_api_schema_change_is_an_error() {
    let w = World::new();
    w.http.push(
        "https://example.org/api/disclosures",
        HttpResponse::ok(r#"{"data": {"oops": []}}"#),
    );
    w.http.push(
        "https://example.org/api/disclosures",
        HttpResponse::ok("not json"),
    );
    let src = w.source(KAP);
    let e = src.poll().await.unwrap_err().to_string();
    assert!(e.contains("items_pointer"), "{e}");
    assert!(src
        .poll()
        .await
        .unwrap_err()
        .to_string()
        .contains("not valid JSON"));
}

#[tokio::test]
async fn json_api_root_array_unix_millis_and_content_hash_keys() {
    let w = World::new();
    w.push("https://example.org/news", "json_api_epoch.json");
    w.push("https://example.org/news", "json_api_epoch.json");
    let src = w.source(
        r#"
[[ingest.sources]]
type = "json_api"
id = "finnhub_like"
url = "https://example.org/news"
title_pointer = "/headline"
body_pointer = "/summary"
time_pointer = "/datetime"
time_format = "unix_millis"
"#,
    );
    let items = src.poll().await.unwrap();
    assert_eq!(items.len(), 2);
    assert_eq!(items[0].published_at, Some(at_core::testkit::t0()));
    assert!(
        src.poll().await.unwrap().is_empty(),
        "no id/url: dedup falls back to a content hash"
    );
}

// ---------------------------------------------------------------- telegram

const TG: &str = r#"
[[ingest.sources]]
type = "telegram_bot"
id = "tg"
token_env = "TG_TOKEN"
"#;

#[tokio::test]
async fn telegram_reads_posts_tracks_offset_and_names_channels() {
    let w = World::new();
    w.push("https://api.telegram.org/bot", "telegram_1.json");
    w.push("https://api.telegram.org/bot", "telegram_2.json");
    let src = w.source(TG);
    let items = src.poll().await.unwrap();
    assert_eq!(items.len(), 2, "update 502 has no text");
    assert_eq!(items[0].source_id, "tg:piyasahaber");
    assert_eq!(
        items[0].title,
        "SON DAKİKA: Merkez Bankası sürpriz faiz artırdı iddiası"
    );
    assert_eq!(items[0].url.as_deref(), Some("https://t.me/piyasahaber/7"));
    assert_eq!(items[0].published_at, Some(at_core::testkit::t0()));
    assert_eq!(items[1].source_id, "tg:-100999");
    assert_eq!(items[1].body, "Foto altyazısı");
    assert_eq!(items[1].author.as_deref(), Some("someone"));
    assert_eq!(items[0].source_kind, SourceKind::Social);

    let second = src.poll().await.unwrap();
    assert_eq!(second.len(), 1);
    assert_eq!(second[0].body, "İkinci haber");
    let reqs = w.http.requests();
    assert!(!reqs[0].url.contains("offset="));
    assert!(reqs[1].url.contains("&offset=503"), "{}", reqs[1].url);
}

#[tokio::test]
async fn telegram_allowlist_filters_chats() {
    let w = World::new();
    w.push("https://api.telegram.org/bot", "telegram_1.json");
    let src = w.source(&format!("{TG}chat_allowlist = [\"@PiyasaHaber\"]\n"));
    let items = src.poll().await.unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].source_id, "tg:piyasahaber");
}

#[tokio::test]
async fn telegram_api_failure_is_error_and_offset_is_not_advanced() {
    let w = World::new();
    w.push("https://api.telegram.org/bot", "telegram_error.json");
    w.push("https://api.telegram.org/bot", "telegram_1.json");
    let src = w.source(TG);
    assert!(src
        .poll()
        .await
        .unwrap_err()
        .to_string()
        .contains("Unauthorized"));
    assert_eq!(src.poll().await.unwrap().len(), 2);
    assert!(!w.http.requests()[1].url.contains("offset="));
}

#[tokio::test]
async fn telegram_token_is_scrubbed_from_errors() {
    let w = World::new();
    // No canned response registered for the telegram host: CannedHttp's error echoes the URL.
    w.push("https://unrelated.example/", "rss_tcmb.xml");
    let src = w.source(TG);
    let e = format!("{:#}", src.poll().await.unwrap_err());
    assert!(e.contains("request failed"), "{e}");
    assert!(!e.contains("secret-token"), "token leaked: {e}");
    assert!(e.contains("bot***"), "{e}");
}

// ---------------------------------------------------------------- X

const X: &str = r#"
[[ingest.sources]]
type = "x_recent_search"
id = "x_macro"
query = "(TCMB OR \"faiz kararı\") -is:retweet"
token_env = "X_BEARER"
max_results = 5
"#;

#[tokio::test]
async fn x_search_tracks_since_id_and_names_accounts() {
    let w = World::new();
    w.push(
        "https://api.x.com/2/tweets/search/recent",
        "x_search_1.json",
    );
    w.push(
        "https://api.x.com/2/tweets/search/recent",
        "x_search_empty.json",
    );
    let src = w.source(X);
    let items = src.poll().await.unwrap();
    assert_eq!(items.len(), 2);
    assert_eq!(
        items[0].source_id, "x_macro:43",
        "oldest first; unknown user falls back to author id"
    );
    assert_eq!(items[0].lang, None, "und is not a language");
    assert_eq!(items[1].source_id, "x_macro:macro_tr");
    assert_eq!(
        items[1].title,
        "TCMB faiz kararı sonrası kur & tahvil hareketli https://t.co/abc"
    );
    assert_eq!(
        items[1].url.as_deref(),
        Some("https://x.com/macro_tr/status/1900000000000000002")
    );
    assert_eq!(items[1].lang.as_deref(), Some("tr"));
    assert_eq!(items[1].author.as_deref(), Some("macro_tr"));

    assert!(src.poll().await.unwrap().is_empty());
    let reqs = w.http.requests();
    assert!(
        reqs[0].url.contains("max_results=10"),
        "clamped to API minimum: {}",
        reqs[0].url
    );
    assert!(
        reqs[0]
            .url
            .contains("query=%28TCMB%20OR%20%22faiz%20karar%C4%B1%22%29%20-is%3Aretweet"),
        "{}",
        reqs[0].url
    );
    assert!(!reqs[0].url.contains("since_id"));
    assert!(
        reqs[1].url.ends_with("&since_id=1900000000000000002"),
        "{}",
        reqs[1].url
    );
    assert!(reqs[0].headers.contains(&(
        "Authorization".to_string(),
        "Bearer secret-token".to_string()
    )));
}

#[tokio::test]
async fn x_search_rate_limit_is_an_error() {
    let w = World::new();
    w.http.push(
        "https://api.x.com/2/tweets/search/recent",
        HttpResponse {
            status: 429,
            body: "Too Many Requests".into(),
            headers: Default::default(),
        },
    );
    let e = w.source(X).poll().await.unwrap_err().to_string();
    assert!(e.contains("429"), "{e}");
}

// ---------------------------------------------------------------- reddit

#[tokio::test]
async fn reddit_polls_multi_subreddit_with_user_agent() {
    let w = World::new();
    w.push("https://www.reddit.com/r/", "reddit_new.json");
    w.push("https://www.reddit.com/r/", "reddit_new.json");
    let src = w.source(
        r#"
[[ingest.sources]]
type = "reddit"
id = "reddit_fin"
subreddits = ["Turkey", "BorsaIstanbul"]
user_agent = "autotrader-test/0.1"
"#,
    );
    let items = src.poll().await.unwrap();
    let req = &w.http.requests()[0];
    assert_eq!(
        req.url,
        "https://www.reddit.com/r/Turkey+BorsaIstanbul/new.json?limit=25&raw_json=1"
    );
    assert!(req
        .headers
        .contains(&("User-Agent".to_string(), "autotrader-test/0.1".to_string())));
    assert_eq!(items.len(), 2);
    assert_eq!(items[0].title, "Link post");
    assert_eq!(items[0].author, None, "[deleted] is not an author");
    assert_eq!(items[1].title, "Turkish lira & gold");
    assert_eq!(items[1].body, "Body with html");
    assert_eq!(items[1].source_id, "reddit_fin:Turkey");
    assert_eq!(
        items[1].url.as_deref(),
        Some("https://www.reddit.com/r/Turkey/comments/abc/x/")
    );
    assert_eq!(items[1].published_at, Some(at_core::testkit::t0()));
    assert!(src.poll().await.unwrap().is_empty());
}

#[test]
fn reddit_rejects_bad_subreddit_names() {
    let w = World::new();
    let r = w.sources(
        "[[ingest.sources]]\ntype = \"reddit\"\nid = \"r\"\nsubreddits = [\"a/b\"]\n",
        &no_env,
    );
    assert!(r.is_err());
}

// ---------------------------------------------------------------- replay_jsonl

fn replay_cfg() -> String {
    format!(
        "[[ingest.sources]]\ntype = \"replay_jsonl\"\nid = \"replay\"\npath = \"{}\"\n",
        fixture_path("replay.jsonl")
    )
}

#[tokio::test]
async fn replay_emits_records_as_the_sim_clock_reaches_them() {
    let w = World::new();
    let src = w.source(&replay_cfg());

    // t0 = 09:00:00: only the 09:00 record is due.
    let first = src.poll().await.unwrap();
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].source_id, "reuters");
    assert_eq!(first[0].received_at, at_core::testkit::t0());
    assert!(src.poll().await.unwrap().is_empty(), "never twice");

    // Jump past the other two: delivered in timestamp order, received_at = record time.
    w.clock.advance(Duration::minutes(45));
    let rest = src.poll().await.unwrap();
    assert_eq!(
        rest.iter()
            .map(|i| i.source_id.as_str())
            .collect::<Vec<_>>(),
        ["x_macro:journo", "tcmb_press"]
    );
    assert_eq!(
        rest[0].received_at.to_rfc3339(),
        "2026-03-11T09:10:00+00:00"
    );
    assert_eq!(rest[0].body, "Unconfirmed report");
    assert_eq!(rest[0].source_kind, SourceKind::Social);
    assert_eq!(rest[1].source_kind, SourceKind::Official);
    assert_eq!(rest[1].body, "Politika faizi %45'e yükseltildi.");
    assert_eq!(rest[1].lang.as_deref(), Some("tr"));
    assert_eq!(rest[1].url.as_deref(), Some("https://example.org/k"));
    assert!(src.poll().await.unwrap().is_empty());
}

#[tokio::test]
async fn replay_from_jsonl_reports_the_bad_line() {
    use at_ingest::{IngestConfig, IngestRuntime, ReplayJsonlSource};
    let w = World::new();
    let rt = IngestRuntime::new(w.http.clone(), w.clock.clone(), &IngestConfig::default());
    let err = ReplayJsonlSource::from_jsonl("r", 1, "{\"source_id\":\"a\"}\n", &rt)
        .err()
        .unwrap();
    assert!(format!("{err:#}").contains("line 1"), "{err:#}");
    let ok = ReplayJsonlSource::from_jsonl("r", 1, &fixture("replay.jsonl"), &rt).unwrap();
    assert_eq!(ok.len(), 3);
}

#[test]
fn replay_missing_file_fails_at_build_time() {
    let w = World::new();
    let r = w.sources("[[ingest.sources]]\ntype = \"replay_jsonl\"\nid = \"r\"\npath = \"/nonexistent/x.jsonl\"\n", &no_env);
    assert!(r.is_err());
}

#[tokio::test]
async fn a_restarted_source_skips_items_it_handled_before() {
    // First run: both items are new; each carries its dedup key.
    let w = World::new();
    w.push("https://example.org/tcmb.xml", "rss_tcmb.xml");
    let items = w.source(RSS).poll().await.unwrap();
    assert_eq!(items.len(), 2);
    let keys: Vec<String> = items
        .iter()
        .map(|i| {
            i.metadata
                .get(at_ingest::DEDUP_KEY)
                .cloned()
                .expect("dedup key stored")
        })
        .collect();

    // Restart remembering only the first item: the feed still lists both, only the second is new.
    let w = World::new();
    w.push("https://example.org/tcmb.xml", "rss_tcmb.xml");
    let cfg = at_ingest::IngestConfig::from_toml_str(RSS).unwrap();
    let mut seen = std::collections::BTreeMap::new();
    seen.insert("tcmb_press".to_string(), vec![keys[0].clone()]);
    let src = at_ingest::build_sources_seeded(&cfg, w.http.clone(), w.clock.clone(), &no_env, seen)
        .unwrap()
        .remove(0);
    let again = src.poll().await.unwrap();
    assert_eq!(again.len(), 1);
    assert_eq!(again[0].title, items[1].title);
}

// ---------------------------------------------------------------- bluesky

const BSKY: &str = r#"
[[ingest.sources]]
type = "bluesky"
id = "bsky"
accounts = ["@EconReporter.bsky.social", "missing.bsky.social"]
"#;

#[tokio::test]
async fn bluesky_reads_each_account_as_its_own_source_and_skips_reposts() {
    let w = World::new();
    w.push(
        "https://public.api.bsky.app/xrpc/app.bsky.feed.getAuthorFeed?actor=econreporter.bsky.social",
        "bluesky_author_feed_shape.json",
    );
    w.http.push(
        "https://public.api.bsky.app/xrpc/app.bsky.feed.getAuthorFeed?actor=missing.bsky.social",
        HttpResponse {
            status: 400,
            body: "{\"error\":\"InvalidRequest\"}".into(),
            headers: Default::default(),
        },
    );
    let src = w.source(BSKY);
    assert_eq!(src.poll_interval().as_secs(), 180);
    let items = src.poll().await.unwrap();
    assert_eq!(
        items.len(),
        1,
        "repost and image-only post skipped; failing account tolerated"
    );
    let it = &items[0];
    assert_eq!(it.source_id, "bsky:econreporter.bsky.social");
    assert_eq!(it.source_kind, SourceKind::Social);
    assert!(it.title.starts_with("Central bank keeps the policy rate"));
    assert_eq!(
        it.url.as_deref(),
        Some("https://bsky.app/profile/econreporter.bsky.social/post/3kxyzpost1")
    );
    assert_eq!(it.lang.as_deref(), Some("en"));
    // Same feed again: nothing new.
    w.push(
        "https://public.api.bsky.app/xrpc/app.bsky.feed.getAuthorFeed?actor=econreporter.bsky.social",
        "bluesky_author_feed_shape.json",
    );
    assert!(src.poll().await.unwrap().is_empty());
}

// ---------------------------------------------------------------- telegram (user API)

struct FakeChannels(std::sync::Mutex<Vec<Vec<at_ingest::sources::telegram_user::TgMessage>>>);

#[async_trait::async_trait]
impl at_ingest::sources::telegram_user::ChannelReader for FakeChannels {
    async fn recent(
        &self,
        channel: &str,
        _limit: usize,
    ) -> anyhow::Result<Vec<at_ingest::sources::telegram_user::TgMessage>> {
        anyhow::ensure!(channel != "brokenchannel", "channel unavailable");
        let mut q = self.0.lock().unwrap();
        Ok(if q.is_empty() {
            Vec::new()
        } else {
            q.remove(0)
        })
    }
}

#[tokio::test]
async fn telegram_channels_hand_on_only_new_text_messages() {
    use at_core::{Clock, Source};
    use at_ingest::sources::telegram_user::TgMessage;
    let w = World::new();
    let now = w.clock.now();
    let msg = |id, text: &str| TgMessage {
        id,
        text: text.into(),
        date: now,
    };
    let fake = std::sync::Arc::new(FakeChannels(std::sync::Mutex::new(vec![
        vec![
            msg(10, "Faiz kararı açıklandı: politika faizi sabit"),
            msg(11, ""),
            msg(9, "Older message"),
        ],
        vec![
            msg(11, ""),
            msg(10, "Faiz kararı açıklandı: politika faizi sabit"),
            msg(12, "Altın rekor kırdı"),
        ],
    ])));
    let cfg: at_ingest::config::TelegramUserConfig = toml::from_str(
        r#"id = "tg"
channels = ["@economy_news", "brokenchannel"]
session_file = "unused.json""#,
    )
    .unwrap();
    let rt = at_ingest::IngestRuntime::new(
        w.http.clone(),
        w.clock.clone(),
        &at_ingest::IngestConfig::default(),
    );
    let src = at_ingest::sources::TelegramUserSource::new(&cfg, fake, &rt).unwrap();
    let first = src.poll().await.unwrap();
    let titles: Vec<_> = first.iter().map(|i| i.title.as_str()).collect();
    assert_eq!(
        titles,
        [
            "Older message",
            "Faiz kararı açıklandı: politika faizi sabit"
        ]
    );
    assert_eq!(first[1].source_id, "tg:economy_news");
    assert_eq!(
        first[1].url.as_deref(),
        Some("https://t.me/economy_news/10")
    );
    let second = src.poll().await.unwrap();
    assert_eq!(second.len(), 1);
    assert_eq!(second[0].title, "Altın rekor kırdı");
}

#[test]
fn telegram_channels_are_skipped_until_set_up() {
    let w = World::new();
    let toml = r#"
[[ingest.sources]]
type = "telegram_user"
id = "tg"
channels = ["economy_news"]
session_file = "does/not/exist.json"
"#;
    // No API keys, no login: built without it (a warning), not a start-up failure.
    let built = w.sources(toml, &|_| Some("123".to_string())).unwrap();
    assert!(built.is_empty());
}
