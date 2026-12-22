//! Operations HTTP API (axum).
//!
//! | Route | Purpose |
//! |---|---|
//! | `GET /health` | 200 if the last tick is younger than 3 tick intervals, else 503 (always unauthenticated) |
//! | `GET /metrics` | Prometheus text |
//! | `GET /trace/{id}` | causal trace for any id in the chain (JSON) |
//! | `GET /journal?kind=&limit=` | newest journal entries |
//! | `POST /halt` | engage the kill switch; optional body `{"reason": "..."}` |
//! | `POST /api/game-mode` | pause or resume the local AI; body `{"on": true}` or `{"on": false}` |
//!
//! There is deliberately **no resume endpoint**: resuming means deleting `<data_dir>/KILL` and
//! restarting, done from the CLI by a human. The server binds loopback by default; a non-loopback
//! bind is refused unless `ops_token_env` names a set environment variable, in which case every
//! route except `/health` requires `Authorization: Bearer <token>`.

use std::net::SocketAddr;
use std::sync::Arc;

use axum::extract::{Path, Query, Request, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::json;
use tokio::sync::watch;

use at_core::Id;

use crate::pipeline::Pipeline;
use crate::supervisor::wait_shutdown;

const KNOWN_KINDS: [&str; 8] = [
    "raw_item",
    "event_update",
    "signal",
    "risk_decision",
    "order",
    "fill",
    "alert",
    "snapshot",
];
const DEFAULT_JOURNAL_LIMIT: usize = 100;
const MAX_JOURNAL_LIMIT: usize = 1_000;
const MAX_REASON_CHARS: usize = 200;

#[derive(Clone)]
pub(crate) struct AppState {
    pub(crate) pipeline: Arc<Pipeline>,
    token: Option<Arc<str>>,
}

fn err(status: StatusCode, msg: impl Into<String>) -> Response {
    (status, Json(json!({ "error": msg.into() }))).into_response()
}

/// Build the router, reading the bearer token (if configured) from the environment.
pub fn router(pipeline: Arc<Pipeline>) -> anyhow::Result<Router> {
    let token = match &pipeline.config().ops_token_env {
        Some(name) => Some(
            std::env::var(name)
                .ok()
                .filter(|v| !v.is_empty())
                .ok_or_else(|| {
                    anyhow::anyhow!("environment variable {name} (ops_token_env) is not set")
                })?,
        ),
        None => None,
    };
    Ok(router_with_token(pipeline, token))
}

/// Build the router with an explicit bearer token (`None` = unauthenticated, loopback use only).
pub fn router_with_token(pipeline: Arc<Pipeline>, token: Option<String>) -> Router {
    let state = AppState {
        pipeline,
        token: token.map(Into::into),
    };
    let protected = Router::new()
        .route("/metrics", get(metrics))
        .route("/trace/{id}", get(trace))
        .route("/journal", get(journal))
        .route("/halt", post(halt))
        .route("/api/game-mode", post(game_mode))
        .route("/", get(crate::dashboard::page))
        .route("/api/summary", get(crate::dashboard::summary))
        .route("/api/equity", get(crate::dashboard::equity))
        .route("/api/news", get(crate::dashboard::news))
        .route("/api/trades", get(crate::dashboard::trades))
        .route("/api/pending", get(crate::dashboard::pending))
        .route("/api/ui-version", get(crate::dashboard::ui_version))
        .route("/api/markets", get(crate::dashboard::markets))
        .route("/api/learning", get(crate::dashboard::learning))
        .route("/api/strategy", get(crate::dashboard::strategy))
        .route_layer(middleware::from_fn_with_state(state.clone(), require_token));
    Router::new()
        .route("/health", get(health))
        .merge(protected)
        .with_state(state)
}

/// Serve the ops API on `pipeline.config().ops_bind` until `shutdown` becomes true.
pub async fn serve(pipeline: Arc<Pipeline>, shutdown: watch::Receiver<bool>) -> anyhow::Result<()> {
    let addr: SocketAddr = pipeline.config().ops_bind.parse().map_err(|e| {
        anyhow::anyhow!(
            "platform.ops_bind {:?} is not a socket address: {e}",
            pipeline.config().ops_bind
        )
    })?;
    let app = router(pipeline.clone())?;
    if !addr.ip().is_loopback() && pipeline.config().ops_token_env.is_none() {
        anyhow::bail!(
            "refusing to bind the ops API to non-loopback {addr} without platform.ops_token_env"
        );
    }
    let listener = tokio::net::TcpListener::bind(addr).await?;
    serve_listener(listener, app, shutdown).await
}

/// Serve `app` on an already-bound listener (tests bind port 0).
pub async fn serve_listener(
    listener: tokio::net::TcpListener,
    app: Router,
    mut shutdown: watch::Receiver<bool>,
) -> anyhow::Result<()> {
    tracing::info!(addr = ?listener.local_addr().ok(), "ops API listening");
    axum::serve(listener, app)
        .with_graceful_shutdown(async move { wait_shutdown(&mut shutdown).await })
        .await?;
    Ok(())
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Without a token the API is for this computer only: refuse requests addressed to any other host
/// name, so a web page cannot read the portfolio through DNS rebinding.
fn host_is_loopback(req: &Request) -> bool {
    let Some(host) = req
        .headers()
        .get(header::HOST)
        .and_then(|h| h.to_str().ok())
    else {
        return true; // HTTP/1.0 or a test request without a Host header
    };
    let name = if let Some(rest) = host.strip_prefix('[') {
        rest.split(']').next().unwrap_or("")
    } else {
        host.rsplit_once(':').map_or(host, |(n, _)| n)
    };
    matches!(
        name.to_ascii_lowercase().as_str(),
        "127.0.0.1" | "localhost" | "::1"
    )
}

async fn require_token(State(st): State<AppState>, req: Request, next: Next) -> Response {
    if st.token.is_none() && !host_is_loopback(&req) {
        return err(
            StatusCode::FORBIDDEN,
            "this API only answers requests addressed to this computer",
        );
    }
    if let Some(expected) = &st.token {
        let ok = req
            .headers()
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "))
            .is_some_and(|got| constant_time_eq(got.as_bytes(), expected.as_bytes()));
        if !ok {
            let mut r = err(StatusCode::UNAUTHORIZED, "missing or invalid bearer token");
            r.headers_mut()
                .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
            return r;
        }
    }
    next.run(req).await
}

async fn health(State(st): State<AppState>) -> Response {
    let h = st.pipeline.health();
    let code = if h.ok {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    (code, Json(h)).into_response()
}

async fn metrics(State(st): State<AppState>) -> Response {
    (
        [(
            header::CONTENT_TYPE,
            "text/plain; version=0.0.4; charset=utf-8",
        )],
        st.pipeline.metrics().render(),
    )
        .into_response()
}

async fn trace(State(st): State<AppState>, Path(raw): Path<String>) -> Response {
    let Ok(id) = raw.parse::<Id>() else {
        return err(StatusCode::BAD_REQUEST, "id must be a UUID");
    };
    let journal = st.pipeline.journal().clone();
    match tokio::task::spawn_blocking(move || journal.trace(id)).await {
        Ok(Ok(t)) if t.is_empty() => {
            err(StatusCode::NOT_FOUND, "no journal entry answers to this id")
        }
        Ok(Ok(t)) => {
            let summary = t.summary();
            Json(json!({
                "query": t.query,
                "matched": t.matched,
                "truncated": t.truncated,
                "count": t.entries.len(),
                "summary": summary,
                "entries": t.entries,
            }))
            .into_response()
        }
        Ok(Err(e)) => err(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("journal error: {e:#}"),
        ),
        Err(e) => err(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("journal task failed: {e}"),
        ),
    }
}

#[derive(Deserialize)]
struct JournalQuery {
    kind: Option<String>,
    limit: Option<usize>,
}

async fn journal(State(st): State<AppState>, Query(q): Query<JournalQuery>) -> Response {
    if let Some(k) = &q.kind {
        if !KNOWN_KINDS.contains(&k.as_str()) {
            return err(
                StatusCode::BAD_REQUEST,
                format!("unknown kind {k:?}; expected one of {KNOWN_KINDS:?}"),
            );
        }
    }
    let limit = q
        .limit
        .unwrap_or(DEFAULT_JOURNAL_LIMIT)
        .clamp(1, MAX_JOURNAL_LIMIT);
    let journal = st.pipeline.journal().clone();
    match tokio::task::spawn_blocking(move || journal.tail(q.kind.as_deref(), limit)).await {
        Ok(Ok(entries)) => {
            Json(json!({ "count": entries.len(), "entries": entries })).into_response()
        }
        Ok(Err(e)) => err(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("journal error: {e:#}"),
        ),
        Err(e) => err(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("journal task failed: {e}"),
        ),
    }
}

#[derive(Deserialize)]
struct GameModeRequest {
    on: bool,
}

/// Game mode on: the `AI_PAUSED` file is written (so it survives restarts) and the AI pauses at
/// once; the engine frees the GPU within seconds. Off: the file is removed and the AI resumes.
async fn game_mode(State(st): State<AppState>, Json(req): Json<GameModeRequest>) -> Response {
    let file = st.pipeline.config().data_dir.join("AI_PAUSED");
    let written = if req.on {
        std::fs::write(&file, "paused from the dashboard\n")
    } else {
        match std::fs::remove_file(&file) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    };
    if let Err(e) = written {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": format!("could not update {}: {e}", file.display()) })),
        )
            .into_response();
    }
    st.pipeline.set_ai_paused(req.on);
    Json(json!({ "ai_paused": req.on })).into_response()
}

#[derive(Deserialize, Default)]
struct HaltRequest {
    reason: Option<String>,
}

async fn halt(State(st): State<AppState>, body: Option<Json<HaltRequest>>) -> Response {
    let requested = body.and_then(|Json(b)| b.reason).unwrap_or_default();
    let cleaned: String = requested
        .chars()
        .filter(|c| !c.is_control())
        .take(MAX_REASON_CHARS)
        .collect();
    let reason = if cleaned.trim().is_empty() {
        "halt requested via ops API".to_string()
    } else {
        format!("halt requested via ops API: {}", cleaned.trim())
    };
    let newly = st.pipeline.halt(&reason).await;
    Json(json!({ "halted": true, "newly_activated": newly, "reason": reason, "resume": "operator only: delete <data_dir>/KILL and restart" }))
        .into_response()
}
