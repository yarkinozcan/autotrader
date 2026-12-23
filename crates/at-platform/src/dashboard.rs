//! Read-only data for the desktop dashboard (`GET /` and `/api/*` on the ops listener).
//!
//! Everything comes from the journal and the in-memory market data, so the dashboard shows
//! exactly what the engine recorded. Nothing here can place or change orders.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use at_core::MarketData;
use axum::extract::{Query, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use chrono::Duration;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::journal::EquityBucket;
use crate::ops_api::AppState;
use crate::pipeline::Pipeline;

/// Static description of a tradeable asset, for labels in the dashboard.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AssetInfo {
    pub symbol: String,
    pub name: String,
    pub class: String,
    pub venue: String,
    pub currency: String,
}

/// Built-in copy of the page, used only when `<dashboard_dir>/index.html` is missing.
pub(crate) const PAGE: &str = include_str!("../../../dashboard/index.html");

fn page_path(p: &Pipeline) -> std::path::PathBuf {
    p.config().dashboard_dir.join("index.html")
}

/// The dashboard page, read from disk on every request: replacing the file updates the
/// dashboard without touching the engine.
pub(crate) async fn page(State(AppState { pipeline: p, .. }): State<AppState>) -> Response {
    let body = match tokio::fs::read_to_string(page_path(&p)).await {
        Ok(s) => s,
        Err(e) => {
            tracing::debug!(error = %e, "dashboard file not readable; serving the built-in copy");
            PAGE.to_string()
        }
    };
    (
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        body,
    )
        .into_response()
}

/// Identifies the page version on disk (modification time and size). Open dashboards poll it
/// and reload themselves when it changes.
pub(crate) async fn ui_version(State(AppState { pipeline: p, .. }): State<AppState>) -> Response {
    let version = match tokio::fs::metadata(page_path(&p)).await {
        Ok(m) => {
            let modified = m
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_millis());
            format!("{modified}-{}", m.len())
        }
        Err(_) => "builtin".to_string(),
    };
    Json(json!({ "version": version })).into_response()
}

fn internal(e: anyhow::Error) -> Response {
    (StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")).into_response()
}

fn data(entry_payload: &Value) -> &Value {
    &entry_payload["data"]
}

/// Lira per dollar over time, so the dashboard can show everything in dollars. Hourly USDT/TRY
/// from `<data_dir>/research/usdttry.csv` when present, otherwise the daily closes in
/// `<data_dir>/history/USDTRY.csv`; the latest live quote is used for "now".
pub(crate) struct Fx {
    rates: BTreeMap<i64, f64>,
    now: f64,
}

impl Fx {
    /// `None` without any rate history: the dashboard then stays in lira.
    pub(crate) fn load(p: &Pipeline) -> Option<Fx> {
        let dir = &p.config().data_dir;
        let mut rates = BTreeMap::new();
        // Daily closes first, hourly rates override where both exist.
        if let Ok(text) = std::fs::read_to_string(dir.join("history").join("USDTRY.csv")) {
            for line in text.lines().skip(1) {
                let mut f = line.split(',');
                let day = f
                    .next()
                    .and_then(|d| chrono::NaiveDate::parse_from_str(d, "%Y-%m-%d").ok());
                let rate = f.next().and_then(|r| r.trim().parse::<f64>().ok());
                if let (Some(day), Some(rate)) = (day, rate) {
                    if let Some(t) = day.and_hms_opt(21, 0, 0) {
                        rates.insert(t.and_utc().timestamp(), rate);
                    }
                }
            }
        }
        if let Ok(text) = std::fs::read_to_string(dir.join("research").join("usdttry.csv")) {
            for line in text.lines().skip(1) {
                let f: Vec<&str> = line.split(',').collect();
                let t = f.first().and_then(|t| t.parse::<i64>().ok());
                let close = f.get(4).and_then(|c| c.trim().parse::<f64>().ok());
                if let (Some(t), Some(close)) = (t, close) {
                    rates.insert(t, close);
                }
            }
        }
        rates.retain(|_, r| r.is_finite() && *r > 0.0);
        let latest = *rates.values().next_back()?;
        let now = p
            .market_data()
            .quote("USDTRY")
            .map(|q| q.last)
            .filter(|r| r.is_finite() && *r > 0.0)
            .unwrap_or(latest);
        Some(Fx { rates, now })
    }

    fn at(&self, t: chrono::DateTime<chrono::Utc>) -> f64 {
        self.rates
            .range(..=t.timestamp())
            .next_back()
            .or_else(|| self.rates.iter().next())
            .map_or(self.now, |(_, r)| *r)
    }

    fn at_value(&self, v: &Value) -> f64 {
        v.as_str()
            .and_then(|s| s.parse::<chrono::DateTime<chrono::Utc>>().ok())
            .map_or(self.now, |t| self.at(t))
    }
}

/// Average dollar cost per unit of each open lira-priced position: every buy converted at the
/// rate of its own day.
fn dollar_costs(p: &Pipeline, fx: &Fx) -> anyhow::Result<HashMap<String, f64>> {
    let mut book: HashMap<String, (f64, f64)> = HashMap::new();
    let mut fills = p.journal().tail(Some("fill"), 100_000)?;
    fills.sort_by_key(|e| e.seq);
    for e in &fills {
        let f = data(&e.payload);
        let (Some(sym), Some(qty), Some(price)) = (
            f["symbol"].as_str(),
            f["quantity"].as_f64(),
            f["price"].as_f64(),
        ) else {
            continue;
        };
        let (held, cost) = book.entry(sym.to_string()).or_default();
        if f["side"].as_str() == Some("buy") {
            *held += qty;
            *cost += qty * price / fx.at_value(&f["at"]);
        } else if *held > 0.0 {
            let kept = ((*held - qty) / *held).max(0.0);
            *held *= kept;
            *cost *= kept;
        }
    }
    Ok(book
        .into_iter()
        .filter(|(_, (q, _))| *q > 0.0)
        .map(|(s, (q, c))| (s, c / q))
        .collect())
}

fn is_dollar_priced(assets: &[AssetInfo], symbol: &str) -> bool {
    assets
        .iter()
        .any(|a| a.symbol == symbol && a.currency == "USD")
}

/// Balance, period P&L, holdings and 24-hour activity.
pub(crate) async fn summary(State(AppState { pipeline: p, .. }): State<AppState>) -> Response {
    let waiting = p.pending().await.len();
    match build_summary(&p).map(|mut v| {
        v["waiting_trades"] = json!(waiting);
        v
    }) {
        Ok(v) => Json(v).into_response(),
        Err(e) => internal(e),
    }
}

fn build_summary(p: &Pipeline) -> anyhow::Result<Value> {
    let now = p.clock().now();
    let health = p.health();
    let snap = match p.latest_snapshot() {
        Some(s) => Some(s),
        None => match p.journal().tail(Some("snapshot"), 1)?.into_iter().next() {
            Some(e) => serde_json::from_value(data(&e.payload).clone()).ok(),
            None => None,
        },
    };
    let assets = p.dashboard_assets();
    let name_of = |sym: &str| {
        assets
            .iter()
            .find(|a| a.symbol == sym)
            .map(|a| (a.name.clone(), a.class.clone()))
            .unwrap_or_else(|| (sym.to_string(), String::new()))
    };

    let Some(snap) = snap else {
        return Ok(json!({
            "now": now, "health": health, "has_portfolio": false,
            "kill_reason": p.kill_switch().reason(),
        }));
    };
    let fx_hist = Fx::load(p);
    let rate = fx_hist.as_ref().map_or(1.0, |f| f.now);
    let costs = match &fx_hist {
        Some(f) => dollar_costs(p, f)?,
        None => HashMap::new(),
    };
    let equity = snap.equity / rate;
    let mut holdings = Vec::new();
    let mut invested = 0.0;
    for pos in &snap.positions {
        let (name, class) = name_of(&pos.symbol);
        let denom = pos.quantity * pos.market_price;
        let fx = if denom.abs() > 0.0 {
            pos.market_value / denom
        } else {
            1.0
        };
        let value = pos.market_value / rate;
        // Shown in dollars when a rate is known. Dollar-quoted assets need no conversion.
        let (avg_price, price) = if fx_hist.is_none() || is_dollar_priced(assets, &pos.symbol) {
            (pos.avg_price, pos.market_price)
        } else {
            let avg = costs.get(&pos.symbol).copied();
            (avg.unwrap_or(pos.avg_price / rate), pos.market_price / rate)
        };
        let cost = if fx_hist.is_none() {
            pos.quantity * avg_price * fx
        } else {
            pos.quantity * avg_price
        };
        let unrealized = value - cost;
        invested += value;
        holdings.push(json!({
            "symbol": pos.symbol, "name": name, "class": class,
            "quantity": pos.quantity, "avg_price": avg_price, "price": price,
            "value": value,
            "weight": if equity > 0.0 { value / equity } else { 0.0 },
            "unrealized": unrealized,
            "unrealized_pct": if cost.abs() > 0.0 { unrealized / cost.abs() } else { 0.0 },
        }));
    }
    holdings.sort_by(|a, b| {
        b["value"]
            .as_f64()
            .unwrap_or(0.0)
            .total_cmp(&a["value"].as_f64().unwrap_or(0.0))
    });

    let mut pnl = Vec::new();
    let periods: [(&str, Option<Duration>); 4] = [
        ("24 hours", Some(Duration::hours(24))),
        ("7 days", Some(Duration::days(7))),
        ("30 days", Some(Duration::days(30))),
        ("Since start", None),
    ];
    for (label, span) in periods {
        let from = match span {
            Some(d) => now - d,
            None => chrono::DateTime::<chrono::Utc>::MIN_UTC,
        };
        if let Some((at, base, partial)) = p.journal().equity_at(from)? {
            let base = base / fx_hist.as_ref().map_or(1.0, |f| f.at(at));
            let change = equity - base;
            pnl.push(json!({
                "label": label, "since": at, "start_equity": base, "change": change,
                "pct": if base > 0.0 { change / base } else { 0.0 },
                // The history is shorter than the period: this covers only what exists.
                "partial": partial && span.is_some(),
            }));
        }
    }

    let (counts, approved) = p.journal().activity_since(now - Duration::hours(24))?;
    let count = |k: &str| counts.get(k).copied().unwrap_or(0);
    Ok(json!({
        "now": now,
        "health": health,
        "kill_reason": p.kill_switch().reason(),
        "has_portfolio": true,
        "snapshot_at": snap.at,
        "base_currency": if fx_hist.is_some() { "USD".to_string() } else { snap.base_currency.to_string() },
        "usdtry": fx_hist.as_ref().map(|f| f.now),
        "equity": equity,
        "cash": snap.cash / rate,
        "invested": invested,
        "open_orders": snap.open_orders,
        "pnl": pnl,
        "holdings": holdings,
        "activity_24h": {
            "news_items": count("raw_item"),
            "event_updates": count("event_update"),
            "signals": count("signal"),
            "approved": approved,
            "fills": count("fill"),
        },
    }))
}

#[derive(Deserialize)]
pub(crate) struct RangeQuery {
    range: Option<String>,
}

/// Portfolio value over time. `range` = `1d`, `7d`, `30d` (default) or `all`.
pub(crate) async fn equity(
    State(AppState { pipeline: p, .. }): State<AppState>,
    Query(q): Query<RangeQuery>,
) -> Response {
    let now = p.clock().now();
    let (since, bucket) = match q.range.as_deref().unwrap_or("30d") {
        "1d" => (now - Duration::days(1), EquityBucket::Minute),
        "7d" => (now - Duration::days(7), EquityBucket::Hour),
        "30d" => (now - Duration::days(30), EquityBucket::Hour),
        "all" => (chrono::DateTime::<chrono::Utc>::MIN_UTC, EquityBucket::Day),
        other => {
            return (StatusCode::BAD_REQUEST, format!("unknown range {other:?}")).into_response()
        }
    };
    let fx = Fx::load(&p);
    match p.journal().equity_series(since, bucket) {
        Ok(rows) => Json(
            rows.into_iter()
                .map(|(at, equity, cash)| {
                    let r = fx.as_ref().map_or(1.0, |f| f.at(at));
                    json!({"at": at, "equity": equity / r, "cash": cash / r})
                })
                .collect::<Vec<_>>(),
        )
        .into_response(),
        Err(e) => internal(e),
    }
}

#[derive(Deserialize)]
pub(crate) struct LimitQuery {
    limit: Option<usize>,
}

/// Latest stories (one row per event, newest first) with their trust level and any trade ideas.
pub(crate) async fn news(
    State(AppState { pipeline: p, .. }): State<AppState>,
    Query(q): Query<LimitQuery>,
) -> Response {
    match build_news(&p, q.limit.unwrap_or(40).clamp(1, 200)) {
        Ok(v) => Json(v).into_response(),
        Err(e) => internal(e),
    }
}

fn build_news(p: &Pipeline, limit: usize) -> anyhow::Result<Value> {
    let updates = p.journal().tail(Some("event_update"), limit * 8)?;
    let signals = p.journal().tail(Some("signal"), 500)?;
    let decisions = p.journal().tail(Some("risk_decision"), 500)?;

    let mut verdict_by_signal: HashMap<String, (String, Vec<String>)> = HashMap::new();
    for d in &decisions {
        let d = data(&d.payload);
        if let Some(sid) = d["signal_id"].as_str() {
            let reasons = d["reasons"]
                .as_array()
                .map(|r| {
                    r.iter()
                        .filter_map(|x| x.as_str().map(String::from))
                        .collect()
                })
                .unwrap_or_default();
            verdict_by_signal.insert(
                sid.to_string(),
                (d["verdict"].as_str().unwrap_or("").to_string(), reasons),
            );
        }
    }
    let mut ideas_by_event: HashMap<String, Vec<Value>> = HashMap::new();
    for s in &signals {
        let s = data(&s.payload);
        let Some(eid) = s["event_id"].as_str() else {
            continue;
        };
        let sid = s["id"].as_str().unwrap_or("");
        let (verdict, reasons) = verdict_by_signal.get(sid).cloned().unwrap_or_default();
        let idea = json!({
            "symbol": s["symbol"], "direction": s["direction"], "confidence": s["confidence"],
            "expected_move": s["expected_move"], "verdict": verdict,
            "reason": reasons.into_iter().next(),
        });
        // One idea per asset and direction: the latest (signals are read oldest first).
        let ideas = ideas_by_event.entry(eid.to_string()).or_default();
        ideas.retain(|i| !(i["symbol"] == idea["symbol"] && i["direction"] == idea["direction"]));
        ideas.push(idea);
    }

    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for u in updates.iter().rev() {
        let d = data(&u.payload);
        let ev = &d["event"];
        let Some(eid) = ev["id"].as_str() else {
            continue;
        };
        if !seen.insert(eid.to_string()) {
            continue;
        }
        let item = &d["trigger_item"];
        out.push(json!({
            "event_id": eid,
            "title": ev["title"],
            "state": ev["state"],
            "credibility": ev["credibility"],
            "independent_sources": ev["independent_sources"],
            "sources": ev["source_ids"],
            "first_seen": ev["first_seen"],
            "last_updated": ev["last_updated"],
            "url": item["url"],
            "latest_source": item["source_id"],
            "ideas": ideas_by_event.remove(eid).unwrap_or_default(),
        }));
        if out.len() >= limit {
            break;
        }
    }
    Ok(Value::Array(out))
}

/// Trades approved but not finished: what, when it will try, its price limit and why.
pub(crate) async fn pending(State(AppState { pipeline: p, .. }): State<AppState>) -> Response {
    let pending = p.pending().await;
    let mut titles: HashMap<String, Value> = HashMap::new();
    if !pending.is_empty() {
        if let Ok(updates) = p.journal().tail(Some("event_update"), 1000) {
            for u in updates {
                let ev = &data(&u.payload)["event"];
                if let Some(id) = ev["id"].as_str() {
                    titles.insert(id.to_string(), ev["title"].clone());
                }
            }
        }
    }
    let assets = p.dashboard_assets();
    let fx = Fx::load(&p);
    let rows: Vec<Value> = pending
        .iter()
        .map(|x| {
            let i = &x.intent;
            let lira = fx.as_ref().filter(|_| !is_dollar_priced(assets, &i.symbol));
            let r = lira.map_or(1.0, |f| f.now);
            let currency = if lira.is_some() {
                Some("USD".to_string())
            } else {
                assets
                    .iter()
                    .find(|a| a.symbol == i.symbol)
                    .map(|a| a.currency.clone())
            };
            json!({
                "intent_id": i.id,
                "symbol": i.symbol,
                "name": assets.iter().find(|a| a.symbol == i.symbol).map(|a| a.name.clone()),
                "currency": currency,
                "side": i.side,
                "kind": i.kind,
                "quantity": i.quantity,
                "filled_qty": x.filled_qty,
                "stage": x.stage,
                "release_at": x.release_at,
                "reference_price": i.reference_price / r,
                "limit_price": i.limit_price.map(|v| v / r),
                "expires_at": i.expires_at,
                "created_at": i.created_at,
                "event_title": i.event_id.and_then(|e| titles.get(&e.to_string()).cloned()),
            })
        })
        .collect();
    Json(rows).into_response()
}

/// Latest fills (paper trades), newest first.
pub(crate) async fn trades(
    State(AppState { pipeline: p, .. }): State<AppState>,
    Query(q): Query<LimitQuery>,
) -> Response {
    let limit = q.limit.unwrap_or(50).clamp(1, 500);
    let fx = Fx::load(&p);
    let assets = p.dashboard_assets();
    match p.journal().tail(Some("fill"), limit) {
        Ok(rows) => Json(
            rows.iter()
                .rev()
                .map(|e| {
                    let f = data(&e.payload);
                    let dollar = is_dollar_priced(assets, f["symbol"].as_str().unwrap_or(""));
                    let r = match &fx {
                        Some(x) if !dollar => x.at_value(&f["at"]),
                        _ => 1.0,
                    };
                    json!({
                        "at": f["at"], "symbol": f["symbol"], "side": f["side"],
                        "quantity": f["quantity"],
                        "price": f["price"].as_f64().map(|v| v / r),
                        "fee": f["fee"].as_f64().map(|v| v / r),
                        "event_id": f["event_id"],
                    })
                })
                .collect::<Vec<_>>(),
        )
        .into_response(),
        Err(e) => internal(e),
    }
}

/// Every configured asset with its latest price and the change over the bars held in memory
/// (since the engine started, at most `hours` back).
#[derive(Deserialize)]
pub(crate) struct MarketQuery {
    hours: Option<i64>,
}

pub(crate) async fn markets(
    State(AppState { pipeline: p, .. }): State<AppState>,
    Query(q): Query<MarketQuery>,
) -> Response {
    let now = p.clock().now();
    let hours = q.hours.unwrap_or(24).clamp(1, 24 * 14);
    let md = p.market_data();
    let fx = Fx::load(&p);
    let mut rows = Vec::new();
    for a in p.dashboard_assets().iter() {
        let quote = md.quote(&a.symbol);
        let bars = md.bars(&a.symbol, now - Duration::hours(hours), now);
        // At most ~240 points per sparkline.
        let step = (bars.len() / 240).max(1);
        // Lira prices become dollar prices. The USDTRY tile keeps showing the exchange rate.
        let fx = fx
            .as_ref()
            .filter(|_| a.currency == "TRY" && a.symbol != "USDTRY");
        let at = |t: chrono::DateTime<chrono::Utc>| fx.map_or(1.0, |f| f.at(t));
        let points: Vec<Value> = bars
            .iter()
            .enumerate()
            .filter(|(i, _)| i % step == 0 || *i + 1 == bars.len())
            .map(|(_, b)| json!([b.start, b.close / at(b.start)]))
            .collect();
        let first = bars.first().map(|b| b.open / at(b.start));
        let last = quote.as_ref().map(|q| q.last / fx.map_or(1.0, |f| f.now));
        rows.push(json!({
            "symbol": a.symbol, "name": a.name, "class": a.class, "venue": a.venue,
            "currency": if fx.is_some() { "USD" } else { a.currency.as_str() },
            "price": last,
            "quote_at": quote.as_ref().map(|q| q.at),
            "change_pct": match (first, last) {
                (Some(f), Some(l)) if f > 0.0 => Some(l / f - 1.0),
                _ => None,
            },
            "points": points,
        }));
    }
    Json(rows).into_response()
}

/// What the map has learned so far (plain text).
pub(crate) async fn learning(State(AppState { pipeline: p, .. }): State<AppState>) -> Response {
    axum::Json(serde_json::json!({ "text": p.learning_report() })).into_response()
}

/// The fast breakout strategy: positions, trades, history test.
pub(crate) async fn strategy(State(AppState { pipeline: p, .. }): State<AppState>) -> Response {
    axum::Json(p.strategy_status()).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_is_self_contained() {
        assert!(PAGE.contains("<!DOCTYPE html>"));
        // No external scripts or styles: the dashboard must work offline and leak nothing.
        assert!(!PAGE.contains("src=\"http"), "external script in dashboard");
        assert!(
            !PAGE.contains("href=\"http"),
            "external stylesheet in dashboard"
        );
    }
}
