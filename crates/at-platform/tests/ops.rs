mod common;

use std::sync::atomic::Ordering;

use axum::body::Body;
use axum::http::{header, Method, Request, StatusCode};
use axum::Router;
use http_body_util::BodyExt;
use serde_json::Value;
use tower::ServiceExt;

use at_core::*;
use at_platform::{router_with_token, Pipeline};
use common::*;

async fn call(
    app: &Router,
    method: Method,
    uri: &str,
    body: Option<&str>,
    token: Option<&str>,
) -> (StatusCode, String, Option<String>) {
    let mut b = Request::builder().method(method).uri(uri);
    if let Some(t) = token {
        b = b.header(header::AUTHORIZATION, format!("Bearer {t}"));
    }
    let req = if let Some(body) = body {
        b.header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_string()))
            .unwrap()
    } else {
        b.body(Body::empty()).unwrap()
    };
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let ct = resp
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(String::from);
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    (status, String::from_utf8(bytes.to_vec()).unwrap(), ct)
}

fn json(s: &str) -> Value {
    serde_json::from_str(s).unwrap_or_else(|e| panic!("not json ({e}): {s}"))
}

#[tokio::test]
async fn health_is_200_then_503_when_ticks_stop() {
    let h = harness();
    let app = router_with_token(h.pipeline.clone(), None);
    let (code, body, _) = call(&app, Method::GET, "/health", None, None).await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(json(&body)["ok"], true);

    h.advance(16); // > 3 x tick_interval_secs (5)
    let (code, body, _) = call(&app, Method::GET, "/health", None, None).await;
    assert_eq!(code, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(json(&body)["ok"], false);

    h.pipeline.tick().await;
    let (code, body, _) = call(&app, Method::GET, "/health", None, None).await;
    assert_eq!(code, StatusCode::OK);
    let v = json(&body);
    assert_eq!(v["kill_switch_active"], false);
    assert_eq!(v["trading_mode"], "normal");
}

#[tokio::test]
async fn metrics_endpoint_serves_prometheus_text() {
    let h = harness();
    h.item("x");
    h.pipeline.tick().await;
    let app = router_with_token(h.pipeline.clone(), None);
    let (code, body, ct) = call(&app, Method::GET, "/metrics", None, None).await;
    assert_eq!(code, StatusCode::OK);
    assert!(ct.unwrap().starts_with("text/plain; version=0.0.4"));
    assert!(
        body.contains("# TYPE at_ticks_total counter\nat_ticks_total 1\n"),
        "{body}"
    );
    assert!(body.contains("at_fills_total 1"));
}

#[tokio::test]
async fn trace_endpoint_reconstructs_the_chain_and_validates_ids() {
    let h = harness();
    let item = h.item("hike");
    h.pipeline.tick().await;
    let fill = h.journal.tail(Some("fill"), 1).unwrap().pop().unwrap();
    let app = router_with_token(h.pipeline.clone(), None);

    let (code, body, _) = call(
        &app,
        Method::GET,
        &format!("/trace/{}", fill.id),
        None,
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK);
    let v = json(&body);
    assert_eq!(v["count"], 6);
    assert_eq!(v["entries"][0]["kind"], "raw_item");
    assert_eq!(v["entries"][0]["id"], item.id.to_string());
    assert_eq!(v["entries"][5]["kind"], "fill");
    assert_eq!(v["summary"].as_array().unwrap().len(), 6);
    assert_eq!(v["truncated"], false);

    let (code, _, _) = call(
        &app,
        Method::GET,
        &format!("/trace/{}", new_id()),
        None,
        None,
    )
    .await;
    assert_eq!(code, StatusCode::NOT_FOUND);
    let (code, body, _) = call(&app, Method::GET, "/trace/not-a-uuid", None, None).await;
    assert_eq!(code, StatusCode::BAD_REQUEST);
    assert!(json(&body)["error"].is_string());
}

#[tokio::test]
async fn journal_endpoint_filters_and_clamps() {
    let h = harness();
    h.item("a");
    h.item("b");
    h.pipeline.tick().await;
    let app = router_with_token(h.pipeline.clone(), None);

    let (code, body, _) = call(&app, Method::GET, "/journal?kind=fill", None, None).await;
    assert_eq!(code, StatusCode::OK);
    let v = json(&body);
    assert_eq!(v["count"], 2);
    assert!(v["entries"]
        .as_array()
        .unwrap()
        .iter()
        .all(|e| e["kind"] == "fill"));

    let (_, body, _) = call(&app, Method::GET, "/journal?limit=3", None, None).await;
    let v = json(&body);
    assert_eq!(v["count"], 3);
    let seqs: Vec<i64> = v["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["seq"].as_i64().unwrap())
        .collect();
    assert!(seqs.windows(2).all(|w| w[0] < w[1]), "ascending: {seqs:?}");

    let (_, body, _) = call(&app, Method::GET, "/journal?limit=0", None, None).await;
    assert_eq!(json(&body)["count"], 1, "limit is clamped to >= 1");
    let (code, _, _) = call(&app, Method::GET, "/journal?kind=bogus", None, None).await;
    assert_eq!(code, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn halt_engages_the_kill_switch_and_there_is_no_resume() {
    let h = harness();
    h.risk.ignore_mode.store(true, Ordering::SeqCst);
    let app = router_with_token(h.pipeline.clone(), None);

    let (code, body, _) = call(
        &app,
        Method::POST,
        "/halt",
        Some(r#"{"reason":"manual\nstop"}"#),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK);
    let v = json(&body);
    assert_eq!(v["halted"], true);
    assert_eq!(v["newly_activated"], true);
    assert_eq!(
        v["reason"], "halt requested via ops API: manualstop",
        "control characters are stripped"
    );
    assert!(h.pipeline.kill_switch().is_active());
    assert_eq!(h.risk.mode(), TradingMode::Halted);
    assert!(h.dir.path().join("KILL").exists());

    // Idempotent; works without a body too.
    let (code, body, _) = call(&app, Method::POST, "/halt", None, None).await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(json(&body)["newly_activated"], false);

    // Nothing can be submitted afterwards.
    h.item("post-halt");
    let st = h.pipeline.tick().await;
    assert_eq!((st.intents_blocked, st.fills), (1, 0));
    assert_eq!(h.risk.mode(), TradingMode::Halted);

    // No resume route, whatever the verb.
    for (m, uri) in [
        (Method::POST, "/resume"),
        (Method::DELETE, "/halt"),
        (Method::PUT, "/halt"),
        (Method::POST, "/kill/clear"),
    ] {
        let (code, _, _) = call(&app, m, uri, None, None).await;
        assert!(
            code == StatusCode::NOT_FOUND || code == StatusCode::METHOD_NOT_ALLOWED,
            "{uri} -> {code}"
        );
    }
    let (code, _, _) = call(&app, Method::GET, "/halt", None, None).await;
    assert_eq!(code, StatusCode::METHOD_NOT_ALLOWED);
    assert!(h.pipeline.kill_switch().is_active());
}

#[tokio::test]
async fn bearer_token_protects_everything_but_health() {
    let h = harness();
    let app = router_with_token(h.pipeline.clone(), Some("s3cret".into()));
    let (code, _, _) = call(&app, Method::GET, "/health", None, None).await;
    assert_eq!(code, StatusCode::OK);
    for (m, uri) in [
        (Method::GET, "/metrics"),
        (Method::GET, "/journal"),
        (Method::POST, "/halt"),
    ] {
        let (code, _, _) = call(&app, m.clone(), uri, None, None).await;
        assert_eq!(code, StatusCode::UNAUTHORIZED, "{uri}");
        let (code, _, _) = call(&app, m, uri, None, Some("wrong")).await;
        assert_eq!(code, StatusCode::UNAUTHORIZED);
    }
    assert!(
        !h.pipeline.kill_switch().is_active(),
        "unauthenticated halt must not take effect"
    );
    let (code, _, _) = call(&app, Method::GET, "/metrics", None, Some("s3cret")).await;
    assert_eq!(code, StatusCode::OK);
    let (code, _, _) = call(&app, Method::POST, "/halt", None, Some("s3cret")).await;
    assert_eq!(code, StatusCode::OK);
    assert!(h.pipeline.kill_switch().is_active());
}

#[tokio::test]
async fn serve_refuses_public_bind_without_token_and_serves_loopback_over_tcp() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::sync::watch;

    let public = harness_with(|c| c.ops_bind = "0.0.0.0:0".into(), vec![]);
    let (_tx, rx) = watch::channel(false);
    let err = at_platform::serve(public.pipeline.clone(), rx)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("non-loopback"), "{err}");

    let bad = harness_with(|c| c.ops_bind = "not an address".into(), vec![]);
    let (_tx, rx) = watch::channel(false);
    assert!(at_platform::serve(bad.pipeline.clone(), rx).await.is_err());

    // Default bind is loopback.
    assert_eq!(
        at_platform::PlatformConfig::default().ops_bind,
        "127.0.0.1:9184"
    );

    let h = harness();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, rx) = watch::channel(false);
    let app = router_with_token(h.pipeline.clone(), None);
    let server = tokio::spawn(at_platform::ops_api::serve_listener(listener, app, rx));
    let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
    s.write_all(b"GET /health HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .await
        .unwrap();
    let mut out = String::new();
    s.read_to_string(&mut out).await.unwrap();
    assert!(out.starts_with("HTTP/1.1 200"), "{out}");
    tx.send(true).unwrap();
    server.await.unwrap().unwrap();
}

#[allow(dead_code)]
fn _assert_pipeline_is_shareable(p: &Pipeline) {
    fn is_send_sync<T: Send + Sync>(_: &T) {}
    is_send_sync(p);
}

#[tokio::test]
async fn dashboard_page_and_data_endpoints() {
    let h = harness();
    h.pipeline
        .set_dashboard_assets(vec![at_platform::AssetInfo {
            symbol: "BTCTRY".into(),
            name: "Bitcoin".into(),
            class: "crypto".into(),
            venue: "crypto".into(),
            currency: "TRY".into(),
        }]);
    h.item("healthy");
    h.pipeline.tick().await;
    let app = router_with_token(h.pipeline.clone(), None);

    let (code, body, ct) = call(&app, Method::GET, "/", None, None).await;
    assert_eq!(code, StatusCode::OK);
    assert!(ct.unwrap().starts_with("text/html"));
    assert!(body.contains("Autotrader"));

    let (code, body, _) = call(&app, Method::GET, "/api/summary", None, None).await;
    assert_eq!(code, StatusCode::OK, "{body}");
    let s = json(&body);
    assert_eq!(s["has_portfolio"], true);
    assert!(s["equity"].as_f64().unwrap() > 0.0);
    let labels: Vec<_> = s["pnl"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["label"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(labels, ["24 hours", "7 days", "30 days", "Since start"]);
    assert_eq!(s["activity_24h"]["fills"], 1);

    let (code, body, _) = call(&app, Method::GET, "/api/equity?range=1d", None, None).await;
    assert_eq!(code, StatusCode::OK);
    assert!(!json(&body).as_array().unwrap().is_empty());
    let (code, _, _) = call(&app, Method::GET, "/api/equity?range=5y", None, None).await;
    assert_eq!(code, StatusCode::BAD_REQUEST);

    let (code, body, _) = call(&app, Method::GET, "/api/news", None, None).await;
    assert_eq!(code, StatusCode::OK);
    let news = json(&body);
    assert_eq!(news[0]["title"], "healthy");
    assert_eq!(news[0]["ideas"][0]["symbol"], "BTCTRY");

    let (code, body, _) = call(&app, Method::GET, "/api/trades", None, None).await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(json(&body).as_array().unwrap().len(), 1);

    let (code, body, _) = call(&app, Method::GET, "/api/markets", None, None).await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(json(&body)[0]["name"], "Bitcoin");
}

#[tokio::test]
async fn dashboard_refuses_foreign_host_names_without_a_token() {
    let h = harness();
    let app = router_with_token(h.pipeline.clone(), None);
    for (host, ok) in [
        ("127.0.0.1:9184", true),
        ("localhost:9184", true),
        ("[::1]:9184", true),
        ("evil.example:9184", false),
        ("127.0.0.1.evil.example", false),
    ] {
        let req = Request::builder()
            .uri("/api/summary")
            .header(header::HOST, host)
            .body(Body::empty())
            .unwrap();
        let code = app.clone().oneshot(req).await.unwrap().status();
        assert_eq!(code == StatusCode::OK, ok, "{host}: {code}");
    }
}

#[tokio::test]
async fn dashboard_page_is_read_from_disk_so_it_updates_without_a_restart() {
    let ui = tempfile::tempdir().unwrap();
    let dir = ui.path().to_path_buf();
    let h = harness_with(move |c| c.dashboard_dir = dir, vec![]);
    let app = router_with_token(h.pipeline.clone(), None);

    // No file yet: the built-in copy is served.
    let (code, body, _) = call(&app, Method::GET, "/", None, None).await;
    assert_eq!(code, StatusCode::OK);
    assert!(body.contains("Autotrader"));
    let (_, v0, _) = call(&app, Method::GET, "/api/ui-version", None, None).await;
    assert_eq!(json(&v0)["version"], "builtin");

    // Install a new page: served on the next load, and the version changes.
    std::fs::write(
        ui.path().join("index.html"),
        "<!DOCTYPE html><p>version one</p>",
    )
    .unwrap();
    let (_, body, _) = call(&app, Method::GET, "/", None, None).await;
    assert!(body.contains("version one"));
    let (_, v1, _) = call(&app, Method::GET, "/api/ui-version", None, None).await;
    assert_ne!(json(&v1)["version"], "builtin");

    std::fs::write(
        ui.path().join("index.html"),
        "<!DOCTYPE html><p>version two, longer</p>",
    )
    .unwrap();
    let (_, body, _) = call(&app, Method::GET, "/", None, None).await;
    assert!(body.contains("version two"));
    let (_, v2, _) = call(&app, Method::GET, "/api/ui-version", None, None).await;
    assert_ne!(json(&v2)["version"], json(&v1)["version"]);
}

#[tokio::test]
async fn game_mode_button_pauses_the_ai_and_survives_restarts_until_turned_off() {
    let h = harness();
    let app = router_with_token(h.pipeline.clone(), None);
    let file = h.pipeline.config().data_dir.join("AI_PAUSED");

    let (code, _, _) = call(
        &app,
        Method::POST,
        "/api/game-mode",
        Some(r#"{"on":true}"#),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK);
    assert!(h.pipeline.ai_paused());
    assert!(
        file.exists(),
        "pause file written so a restart stays paused"
    );

    let (code, _, _) = call(
        &app,
        Method::POST,
        "/api/game-mode",
        Some(r#"{"on":false}"#),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK);
    assert!(!h.pipeline.ai_paused());
    assert!(!file.exists());

    // Turning it off twice is fine.
    let (code, _, _) = call(
        &app,
        Method::POST,
        "/api/game-mode",
        Some(r#"{"on":false}"#),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK);
}

#[tokio::test]
async fn dashboard_shows_dollars_once_a_rate_is_known() {
    let h = harness();
    h.item("healthy");
    h.pipeline.tick().await;
    let app = router_with_token(h.pipeline.clone(), None);
    let get = |path: &'static str| {
        let app = app.clone();
        async move { json(&call(&app, Method::GET, path, None, None).await.1) }
    };
    let lira = get("/api/summary").await;
    let lira_trade = get("/api/trades").await[0]["price"].as_f64().unwrap();

    let dir = h.pipeline.config().data_dir.join("history");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("USDTRY.csv"), "date,close\n2000-01-03,50.0\n").unwrap();

    let usd = get("/api/summary").await;
    assert_eq!(usd["base_currency"], "USD");
    for field in ["equity", "cash", "invested"] {
        let (a, b) = (lira[field].as_f64().unwrap(), usd[field].as_f64().unwrap());
        assert!((a / 50.0 - b).abs() < 1e-6, "{field}: {a} -> {b}");
    }
    let trade = get("/api/trades").await[0]["price"].as_f64().unwrap();
    assert!((lira_trade / 50.0 - trade).abs() < 1e-9);
}
