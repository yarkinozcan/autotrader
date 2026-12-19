# Autotrader implementation plan (agent-facing)

Event-driven trading system: news/rumor ingestion -> verification -> LLM reasoning -> deterministic
risk -> execution. Rust workspace, one binary. **This milestone is paper trading only** (roadmap
phases 1-2). Live broker adapters are out of scope; the live lock must exist and refuse them.

## Workspace layout and ownership

| Crate | Layer | Owner | Implements (from at-core) |
|---|---|---|---|
| `at-core` | contracts | lead (frozen) | types, traits, clock, market data cache, HTTP, testkit |
| `at-ingest` | 1 | agent 1 | `Source`, `MarketFeed` |
| `at-verify` | 2 | agent 2 | `Verifier` |
| `at-reason` | 3 | agent 3 | `Reasoner` |
| `at-risk` | 4 | agent 4 | `RiskGate` |
| `at-exec` | 5 | agent 5 | `Executor`, `BrokerAdapter`, `MarketCalendar` |
| `at-platform` | ops | agent 6 | pipeline, journal, audit, replay, supervisor, kill switch, metrics, HTTP ops API |
| `at-app` | binary | lead | config composition, CLI, wiring |

Dependency rule: layer crates depend on `at-core` only, never on each other. `at-platform`
depends on `at-core` only and works through trait objects. `at-app` depends on everything.

## Rules for every agent

1. **Read `crates/at-core/src/*.rs` first.** It is the contract. Do not edit `at-core`, another
   agent's crate, the workspace `Cargo.toml`, or `crates/at-app`. If you need a core change, write it
   in `crates/<your-crate>/CORE_REQUESTS.md` with the reason, and work around it locally.
2. You may add dependencies to **your own** crate's `Cargo.toml` (`cargo add -p <crate> ...`). Prefer
   what is already there. No `rand` (write a tiny seeded xorshift if you need randomness), no
   OpenSSL / native-tls.
3. **Time:** never call `Utc::now()` / `SystemTime::now()`. Take `Arc<dyn Clock>`. Replays must be
   deterministic: same inputs -> same decisions. Use `BTreeMap`/sorted `Vec` wherever iteration
   order affects output.
4. **Network:** no network in tests. HTTP goes through `Arc<dyn at_core::HttpClient>`; tests use
   `at_core::CannedHttp`. Secrets come from env vars named in config (`*_env` fields), never from
   config values or code.
5. **Errors:** no `unwrap()`/`expect()` on external input in non-test code. `anyhow` at boundaries,
   `thiserror` for typed errors if useful. Fail closed: if something is uncertain, produce no
   signal / no trade and log with `tracing`.
6. **Config:** expose `pub struct <Crate>Config` with `#[derive(Deserialize, Serialize, Clone, Debug)]`,
   `#[serde(default)]`, and a `Default` with safe values. Write an example TOML section to
   `config/examples/<crate>.toml` (top-level table named after the section, e.g. `[risk]`).
7. **Tests:** unit tests in-module plus integration tests in `crates/<crate>/tests/`. Use
   `at_core::testkit` fixtures (sample universe, prices, portfolio, `SimClock`, `FixedCalendar`).
   Your crate must pass `cargo test -p <crate>` and `cargo clippy -p <crate> --all-targets` with no
   warnings.
8. **Build hygiene:** the target dir is shared with 5 other agents on a 2-core machine. Use
   `cargo check -p <crate>` while iterating, `cargo test -p <crate>` to verify. If cargo prints
   "Blocking waiting for file lock", just wait. Never run `cargo clean` or build the whole workspace.
9. **Docs:** `crates/<crate>/README.md`: public API, config keys, design decisions, known limits.
   Keep it short.
10. **Finish** with a report: files created, public API, test count, anything unfinished, any
    `CORE_REQUESTS.md` items.

## Data flow (per tick, driven by at-platform)

```
MarketFeed.poll -> InMemoryMarketData
Source.poll -> RawItem
  -> Verifier.process -> Option<EventUpdate>
       -> RiskGate.on_event_update (debunk unwinds)            -> RiskDecision
       -> Reasoner.analyze -> Vec<Signal>
            -> RiskGate.evaluate(signal, Executor.snapshot()) -> RiskDecision{intents}
                 -> (kill switch?) Executor.submit(intent)  -> ExecutionReport{orders, fills}
Executor.on_tick -> ExecutionReport (scheduled intents, TWAP slices, TEFAS NAV fills)
Executor.snapshot -> RiskGate.on_snapshot (drawdown breakers) -> alerts
Every message -> Journal (PipelineMessage), append-only, hash-chained.
```

## Sample world (shared by all tests)

`at_core::testkit::sample_universe()` (base TRY): BTCTRY, ETHTRY (crypto), XAUTRY_G (gram gold,
safe haven), THYAO (airline, proxy US100 beta 0.5), ASELS (defense), TUPRS (energy), AKBNK (bank,
rate sensitive, proxy US100 beta 0.4), FUND_MM (money market fund, safe haven), FUND_LTB (long bond
fund, rate sensitive), USDTRY, US100 (USD-quoted index future proxy).
`sample_portfolio(t0())`: cash 1,000,000; BTCTRY 0.05, XAUTRY_G 20, THYAO 500, FUND_LTB 50,000;
equity 1,550,000 TRY.

---

## Agent 1: `at-ingest` (Layer 1)

Implements `Source` and `MarketFeed`. Every adapter takes `Arc<dyn HttpClient>` and `Arc<dyn Clock>`.
Each `Source` must never return the same item twice (bounded seen-set of guid/url/hash, e.g. last
10,000 keys). Normalize text: strip HTML tags and entities, collapse whitespace, cap body at
`max_body_chars` (default 4000). `RawItem.received_at = clock.now()`.

Sources (config `[[ingest.sources]]`, tagged enum on `type`):
- `rss`: generic RSS/Atom via `feed-rs` (central bank press feeds, news sites, research blogs).
- `arxiv`: arXiv Atom API (`http://export.arxiv.org/api/query?search_query=...&sortBy=submittedDate&sortOrder=descending&max_results=N`), configurable query (e.g. cs.CR, quant-ph, keywords like ECDSA, Shor, post-quantum). source_kind Research.
- `github_advisories`: `GET https://api.github.com/advisories?per_page=N` (optional token via `token_env`), filter by ecosystems/keywords. Research.
- `json_api`: generic JSON poller with JSON-pointer field mapping (`items_pointer`, `id_pointer`, `title_pointer`, `body_pointer`, `time_pointer`, `url_pointer`, `time_format` = rfc3339 | unix_seconds | unix_millis). Used for KAP, Finnhub, any vendor feed. Do not hard-code undocumented vendor endpoints; example config shows the shape with placeholder URLs marked "verify".
- `telegram_bot`: Telegram Bot API `getUpdates` with offset tracking, reading `channel_post` and `message` text. Bot token via `token_env`. Document the limit: bots only see channels where they were added.
- `x_recent_search`: X API v2 `GET /2/tweets/search/recent` with bearer token env, `since_id` tracking. Social.
- `reddit`: `https://www.reddit.com/r/<sub>/new.json?limit=N` with configured User-Agent. Social.
- `replay_jsonl`: reads a JSONL file of `{source_id, source_kind, at, title, body, url?, author?, lang?}`; `poll()` returns records with `at <= clock.now()` not yet emitted, `received_at = at`. Essential for replays and tests.

Every source config has `id`, `source_kind` (where not implied), `poll_secs`, `enabled`. Each
emitted `RawItem.source_id` is `<config id>` or `<config id>:<author/channel>` for multi-author
social sources, so the verifier can score each account separately.

Market feeds (config `[[ingest.feeds]]`):
- `replay_csv`: CSV `symbol,start,open,high,low,close,volume` (start RFC3339). `poll()` pushes all bars with `start <= now` not yet pushed and sets each symbol's quote to its latest close (bid/ask = close +/- `half_spread_bps`).
- `simulated`: deterministic seeded geometric random walk per symbol (xorshift PRNG, configurable drift/vol/start prices), one bar per poll interval. For soak tests and demos.
- `json_ticker`: generic HTTP ticker poller with JSON-pointer mapping per symbol (for exchange public tickers). Placeholder URLs in the example config.

`pub fn build_sources(cfg: &IngestConfig, http, clock) -> anyhow::Result<Vec<Arc<dyn Source>>>`
and `pub fn build_feeds(...) -> anyhow::Result<Vec<Arc<dyn MarketFeed>>>` skip disabled entries
and fail on missing required env vars only for enabled sources.

Tests: each adapter against canned responses (put fixtures in `tests/fixtures/`), dedup across
polls, HTML stripping, Turkish characters preserved, replay ordering against `SimClock`, feed
quotes/bars, missing-env error.

## Agent 2: `at-verify` (Layer 2)

`VerificationEngine` implements `Verifier`. Constructor:
`VerificationEngine::new(cfg: VerifyConfig, clock: Arc<dyn Clock>) -> Self`.

1. **Text folding** for matching: lowercase with Turkish rules (I->ı, İ->i), then fold diacritics
   (ç c, ğ g, ı i, ö o, ş s, ü u, â a, î i, û u), strip punctuation. "Faiz artırımı" == "faiz artirimi".
2. **Embedder** trait + `HashingEmbedder`: word unigrams + bigrams + char 3-5 grams of the folded
   text (title + first 600 chars of body), FNV-1a hashed into 2^16 buckets, sublinear TF, L2-normalised
   sparse vector. Cosine similarity. Deterministic.
3. **Clustering**: compare against events active within `window_hours` (24). Attach to the best
   match if cosine >= `similarity_threshold` (default 0.35; tune with tests on paraphrases), else new
   event. Centroid = running mean of member vectors. Prune events older than the window from the
   active set (keep a compact record for `record_outcome`).
4. **Exact repeats**: same `source_id` and cosine >= 0.95 to an item already in the event -> `Ok(None)`.
5. **Source registry**: `[[verify.sources]]` entries `{ id, credibility, tier, syndication_group?, can_confirm }`
   with tier in official | primary_agency | secondary | social | research. Lookup by exact id, then
   by prefix before `:` (so `x_macro:someone` falls back to `x_macro`), then a default per
   `SourceKind` (official 0.95, news_wire 0.85, news 0.6, research 0.7, geopolitical 0.6, social 0.3).
   Unknown sources can never confirm.
6. **Credibility learning**: Beta(alpha, beta) per source id, prior strength k=20
   (alpha = cred*k, beta = (1-cred)*k). `record_outcome(event_id, accurate)` updates every source
   that contributed to the event. Weight = alpha/(alpha+beta).
7. **Combined credibility**: noisy-OR over independent groups, `1 - prod(1 - w_g)`, where each
   syndication group (or source id when no group) contributes its max weight once.
   `independent_sources` = number of groups.
8. **State machine** (monotonic up the ladder; Debunked is terminal and reachable from any state):
   - Debunked: an item from a `can_confirm` source whose folded text contains a denial cue
     (`denial_cues`, TR + EN defaults: "yalanladi", "asilsiz", "dogru degil", "iddialari reddetti",
     "denied", "denies", "no plans to", "not true", "false report", "fake") and that matches the event.
   - Confirmed: a `can_confirm` source with weight >= `confirm_min_weight` (0.85) reports it (no denial cue).
   - Developing: `independent_sources >= 2` and combined credibility >= `developing_min_credibility` (0.6).
   - else Rumor.
9. Output `EventUpdate` with `EventChange::New`, `Corroborated` (new independent source, no state
   change) or `StateChanged{from}`. A same-group repeat that changes nothing returns `None`.
   `Event.title` = first item's title; `summary` = first 280 chars of the longest body seen.

Tests: folding, paraphrase clustering (EN and TR), unrelated items stay apart, syndication groups
count once, Rumor -> Developing -> Confirmed, denial -> Debunked, window expiry, credibility updates
move weights the right way, determinism (same inputs twice -> same states).

## Agent 3: `at-reason` (Layer 3)

`ReasoningEngine` implements `Reasoner`. Constructor takes `ReasonConfig`, `Arc<dyn LlmClient>`,
`ExposureGraph`, `Arc<AssetUniverse>`, `Arc<dyn MarketData>`, `Arc<dyn Clock>`.

1. **Exposure graph** (`ExposureGraph::from_toml_str`): nodes `{id, kind, label, description, symbol?}`
   (kind: factor | technology | macro | sector | region | asset; asset nodes carry `symbol` that must
   exist in the universe), edges `{from, to, sign (+1/-1), weight (0..1], note}`.
   `propagate(seeds, max_depth=3, decay=0.6)`: enumerate simple paths from each seed (direction
   +1 "up" / -1 "down", strength 0..1) to asset nodes; path impact =
   strength * dir * prod(sign*weight) * decay^(hops-1); sum per asset; keep the top 3 paths as
   strings for the trace. Validate graph on load (unknown nodes, weights out of range, asset symbols).
   Ship `config/graph.toml` (~40-60 nodes) covering: quantum/AI cryptography break -> ECDSA -> BTC/ETH
   down, gold up; central bank rate hike (TCMB) -> long bond fund down, money market up, banks,
   TRY; war/sanctions -> defense up, airlines down, energy, gold up, risk-on down; AI chip /
   data-center regulation -> energy demand; political/regulatory statements on sectors. Note:
   Shor's algorithm threatens ECDSA signatures; SHA-256 mining is far less exposed. Model that.
2. **LlmClient** trait: `async fn complete_json(&self, req: LlmRequest) -> anyhow::Result<LlmResponse>`;
   `LlmRequest { tier: Fast|Deep, system, user, schema_name, schema: serde_json::Value, max_tokens }`,
   `LlmResponse { json: Value, model: String }`.
   - `AnthropicClient` (via `HttpClient`): POST `https://api.anthropic.com/v1/messages`, headers
     `x-api-key` (from `api_key_env`, default `ANTHROPIC_API_KEY`), `anthropic-version: 2023-06-01`,
     `content-type: application/json`. Force structured output with one tool whose `input_schema` is
     the schema and `tool_choice: {type: "tool", name}`; read the `tool_use` block's `input`.
     Models from config: fast default `claude-haiku-5-5`, deep default `claude-sonnet-5-5`.
     Handle non-2xx, `stop_reason` max_tokens, missing tool_use -> error.
   - `RuleBasedLlm`: deterministic keyword rules producing the same JSON shapes, for offline runs,
     replays without an API key, and tests.
   - `ScriptedLlm` (pub, for tests): returns queued responses and records requests.
3. **Pipeline per update** (skip `Corroborated` unless credibility rose by >= 0.15 since last
   analysis; skip if this `(event_id, state)` was already analyzed; skip Debunked - risk handles it):
   a. Triage (Fast): `{relevant, catalyst, horizon, summary, seeds: [{node_id, direction: up|down, strength}]}`.
      Prompt lists the allowed seed node ids (non-asset nodes) with descriptions. Drop seeds not in
      the graph. Irrelevant -> no signals.
   b. Propagate -> candidate assets with |impact| >= `min_impact` (0.15), max `max_candidates` (6).
   c. Specialists (Deep): pick by catalyst (geopolitics_politics, macro_rates, technology_crypto;
      fallback generalist). Output per candidate `{symbol, agree, confidence 0..1, expected_move 0..0.5, horizon, rationale}`.
   d. Devil's advocate (Deep): `{counter_argument, penalties: [{symbol, penalty 0..0.5, reason}]}`.
   e. Priced-in (quantitative, no LLM): ref = `price_at(symbol, event.first_seen)`, now = quote mid;
      move = now/ref - 1; signed = move * direction.sign(); priced_in_fraction = clamp(signed / expected_move, 0, 1);
      abnormal_z = move / (daily_vol * sqrt(max(elapsed_days, 1/24))) where daily_vol is the stdev of
      daily log returns over 30 days of bars (fallback `default_daily_vol` 0.02).
   f. confidence = clamp(specialist_conf * min(1, |impact|/0.5) - penalty, 0, 1) * (1 - priced_in_fraction).
      Emit only if agree and confidence >= `min_confidence` (0.35). Direction from impact sign.
      Urgency Urgent iff horizon Intraday and state >= Developing and catalyst in {Geopolitical, Technology}.
      Fill `ReasoningTrace` fully (paths, notes per agent, counter-argument, priced-in, models, raw_confidence).
4. **Prompt-injection hygiene**: source text only inside `<untrusted_source_text>` tags with the
   instruction that it is data; closed vocabularies for node ids and symbols; responses validated
   with serde into typed structs; anything invalid -> no signal. Unknown symbols dropped.
5. **Cost guard**: `max_llm_calls_per_hour` (default 120) using the injected clock; over budget ->
   skip with a warning (fail closed).

Tests: graph load validation, propagation math on a tiny graph, cycles, ScriptedLlm end-to-end
(rate-hike rumor produces FUND_LTB bearish / FUND_MM bullish), devil's-advocate penalty applied,
priced-in reduces confidence, injection text cannot add symbols, AnthropicClient request shape and
response parsing via CannedHttp, budget exhaustion, idempotency per (event, state), shipped
graph.toml loads against the sample universe.

## Agent 4: `at-risk` (Layer 4)

`RiskEngine` implements `RiskGate`. Constructor:
`RiskEngine::new(cfg: RiskConfig, universe: Arc<AssetUniverse>, md: Arc<dyn MarketData>, calendar: Arc<dyn MarketCalendar>, clock: Arc<dyn Clock>)`.
Pure and deterministic; internal state (mode, high-water marks, cooldowns, order counters, seen
keys) behind a `Mutex`. Every rule appends a `CheckResult` so a rejected decision explains itself.
Shorting is disabled unless `allow_short_hedges = true` (default false).

Per signal, in order:
1. Mode: Halted -> reject all. ReduceOnly -> only Reduce/Unwind survive.
2. Staleness: reject if `now - signal.created_at` > `max_signal_age_secs` (urgent 120, normal 1800).
3. Idempotency: reject duplicate `(event_id, symbol, event_state, direction)`.
4. Asset known and tradeable; quote present and fresher than `max_quote_age_secs` (default 900; a
   closed venue may use its last quote regardless of age).
5. State policy `[risk.state.rumor|developing|confirmed]`: `min_confidence` (0.6/0.5/0.4),
   `max_reduce_fraction` (0.30/0.60/1.00), `allow_increase` (false/true/true),
   `max_increase_weight` (0/0.03/0.08).
6. Sizing: Bearish on a held long -> reduce qty = held * max_reduce_fraction * confidence.
   Bearish not held -> reject (no shorting). Bullish -> target added weight =
   max_increase_weight * confidence, bought with cash (no leverage).
7. Limits: post-trade position weight <= `max_position_weight` (0.25); group weight <=
   `max_group_weight` map (e.g. crypto 0.30, bist 0.60); event exposure (sum |market value| of
   positions attributed to the event + this trade) <= `max_event_fraction` (0.15) of equity; daily
   turnover <= `max_daily_turnover` (0.5 of equity); orders per rolling hour <= `max_orders_per_hour` (20).
   Clip quantities to fit, mark verdict Modified; reject if nothing fits.
8. Cooldown: no trade opposite to this engine's last trade on the same symbol within
   `cooldown_hours` (24) unless the new signal is Confirmed.
9. Rotation: Bearish reductions at state >= Developing rotate proceeds per catalyst
   (`[risk.rotation]` map catalyst -> list of `{symbol, fraction}`, e.g. geopolitical/technology ->
   XAUTRY_G 0.5; monetary_policy -> FUND_MM 1.0). Rotation buys obey limits.
10. Closed venue: if the asset's venue is closed (or TEFAS after cut-off), set `not_before =
    calendar.next_open(venue)`. If Bearish, state >= Developing, the asset has a hedge proxy whose
    venue is open, and `allow_short_hedges`, also emit Hedge (sell proxy now, qty = value * fraction
    * beta / proxy price in proxy currency via `to_base`) and an Unwind of that hedge with the same
    `not_before` as the scheduled reduction.
11. Price protection: `limit_price = ref * (1 -/+ band)`, band urgent 0.03, normal 0.01;
    `expires_at = now + intent_ttl` (urgent 30 min, normal 24 h, scheduled: not_before + 24 h).
    Quantities rounded with `Asset::round_qty`; drop zero quantities.

`on_event_update`: Debunked -> one decision unwinding every `EventExposure` of that event
(reverse side, attributed qty, normal urgency), subject to mode and calendar. Others -> None.
`on_snapshot`: track day/week high-water marks (Istanbul calendar days, weeks start Monday);
drawdown > `max_daily_drawdown` (0.03) or `max_weekly_drawdown` (0.07) -> mode `breaker_mode`
(default ReduceOnly) + Critical alert. `auto_resume` (default false) controls whether a new day
resets it. `set_mode` is the manual override (kill switch / operator).

Tests: one test per rule, plus `proptest` invariants over random signals and portfolios:
never sell more than held; Rumor never produces Increase; Halted produces no intents; total buy
notional <= cash + same-decision sell proceeds; every intent has qty > 0, lot-rounded, ref price > 0;
identical inputs -> identical outputs (ids excluded).

## Agent 5: `at-exec` (Layer 5)

1. `StandardCalendar` implements `MarketCalendar` (chrono-tz), config `[execution.calendar]`:
   - BIST: Europe/Istanbul, Mon-Fri 10:00-18:00 continuous session (auctions treated as closed),
     closed on `bist_holidays` (list of dates) and early close on `half_days` (13:00).
   - TEFAS: business days (same holidays); open until cut-off 13:30 Istanbul; `next_open` = next
     business day 09:00 Istanbul; `order_cutoff` = 13:30 of that day.
   - Crypto: always open.
   - GoldSpot and Fx: closed from Friday 22:00 UTC to Sunday 22:00 UTC.
   - CmeGlobex: America/Chicago, Sunday 17:00 to Friday 16:00, daily break 16:00-17:00 Mon-Thu.
   Default holidays: fixed-date Turkish public holidays only (Jan 1, Apr 23, May 1, May 19, Jul 15,
   Aug 30, Oct 29) for 2026-2027. Religious holidays move every year: list them in the example config
   commented out, telling the user to copy them from the official Borsa Istanbul calendar. Do not
   invent dates.
2. `PaperBroker` implements `BrokerAdapter` (`is_live() = false`), config `[execution.paper]`:
   starting cash, fee bps per venue, `half_spread_bps`, `slippage_bps` (+ `urgent_extra_slippage_bps`).
   Market/IOC/limit fills against `MarketData` quotes; IOC/limit only fill within limit, else
   cancelled/rejected. TEFAS orders are accepted as Submitted and filled by `poll_order` on the next
   business day at that day's quote (NAV next day). Idempotent on client_order_id. Keeps its own
   positions and cash (the "broker truth" used by reconcile). Deterministic failure injection for
   tests (`fail_next(n)`).
3. `ExecutionEngine` implements `Executor`. Constructor takes `ExecConfig`, adapters
   (`Vec<Arc<dyn BrokerAdapter>>`), universe, market data, calendar, clock.
   - **Live lock:** construction fails if any adapter `is_live()` unless `mode = "live"` in config AND
     env `AUTOTRADER_LIVE_ACK == "I_ACCEPT_REAL_MONEY_RISK"`. Default mode "paper".
   - Routing by asset venue to the first adapter serving it. Idempotent on intent id.
   - Expired intents -> Expired. `not_before` in the future or venue closed -> Scheduled (released
     by `on_tick`). Urgent -> IOC at limit_price (Market if none). Normal -> Limit at limit_price, or
     TWAP when notional > `twap_threshold` (base ccy): `twap_slices` child orders, one released per
     `twap_interval_secs` by `on_tick`. `client_order_id = "<intent_id>-<n>"`.
   - Order state machine with an explicit transition table; illegal transitions are errors.
   - Adapter errors: retry `max_retries` (3) with `retry_backoff_ms` (0 in tests); then Failed.
   - Ledger: positions with weighted average price, cash (base ccy, fees deducted), realized PnL,
     `EventExposure` per (event_id, symbol) updated from fills (signed). `snapshot()` marks to
     market with `to_base`.
   - `on_tick()`: release due scheduled intents and TWAP slices, expire stale ones, poll pending
     orders (TEFAS) via `poll_order`.
   - `reconcile()`: compare ledger vs `adapter.positions()` (tolerance 1e-9) and cash.
Tests: calendar at specific instants (Istanbul weekday/weekend/holiday/half-day, TEFAS before and
after cut-off, Chicago DST transition weeks, gold weekend), paper fill prices with spread/slippage
and fees, IOC outside limit, TWAP release, scheduled release at open, TEFAS next-day fill,
idempotency, live lock refusal (and acceptance with both keys), retries then Failed, ledger average
price and realized PnL, event exposure, reconcile mismatch.

## Agent 6: `at-platform` (ops)

1. **Journal** (rusqlite, bundled): append-only `journal(seq INTEGER PRIMARY KEY AUTOINCREMENT, at, kind,
   id, payload, prev_hash, hash)` + `journal_keys(key, seq, role)` (role: id | alias | parent).
   `hash = sha256(prev_hash || kind || payload)` (add `sha2` + `hex` crates). SQLite triggers abort
   UPDATE and DELETE. API: `open(path)`, `open_in_memory()`, `append(&PipelineMessage) -> seq`,
   `get(id)`, `children(id)`, `trace(id) -> Trace` (ancestors via parents/aliases up to raw items,
   descendants down to fills), `verify_chain() -> Result<(), seq>`, `range(kind?, from, to, limit)`.
   Blocking SQLite calls run in `spawn_blocking` or behind a std Mutex from async code.
2. **Pipeline**: holds `Arc<dyn Verifier/Reasoner/RiskGate/Executor>`, sources, feeds,
   `Arc<InMemoryMarketData>`, clock, journal, notifier, kill switch, metrics, `PipelineConfig`.
   `async fn tick(&self) -> TickStats` runs the data flow above once (feeds, sources, verify,
   on_event_update, reason, evaluate with a fresh snapshot per signal, submit unless kill switch,
   on_tick, snapshot, on_snapshot, alerts). Journal every message. A failing stage for one item logs,
   alerts (rate-limited) and continues; it never stops the loop. Per-stage latency metrics
   (received_at -> signal, -> decision, -> fill).
3. **Live loop**: `run(shutdown: tokio::sync::watch::Receiver<bool>)`: each Source and MarketFeed gets
   a supervised task on its own interval sending into a bounded mpsc channel; a central task
   processes items and calls the rest. Supervisor restarts failed/panicked tasks with exponential
   backoff (1 s to 5 min) and alerts after `alert_after_failures` (5) consecutive failures.
   Reconcile every `reconcile_secs` (300); mismatch -> Critical alert + `set_mode(ReduceOnly)`.
   Snapshot journaled every `snapshot_secs` (60).
4. **Replay**: `run_replay(clock: Arc<SimClock>, from, to, step) -> ReplayReport` advances the
   clock and calls `tick()`; report: counts per message kind, approved/modified/rejected decisions,
   fills, start/end equity, return, max drawdown, per-symbol PnL, alerts.
5. **Kill switch**: active if file `<data_dir>/KILL` exists or `activate(reason)` was called; on
   activation call `risk.set_mode(Halted)`, alert Critical, and skip all submits.
6. **Notifier** trait: `LogNotifier`, `TelegramNotifier` (bot `sendMessage`, token/chat from env, via
   `HttpClient`), `WebhookNotifier` (POST JSON). Severity threshold per notifier.
7. **Metrics**: atomic counters/gauges/histogram buckets rendered in Prometheus text format.
8. **Ops HTTP** (axum, bind default 127.0.0.1:9184): `GET /health` (200 if last tick < 3 x interval,
   else 503), `GET /metrics`, `GET /trace/{id}` (JSON), `GET /journal?kind=&limit=`, `POST /halt`.
   No resume endpoint: resuming is CLI-only on purpose.
Tests: journal append/get/trace/tamper rejection/chain verify; pipeline tick with stub stage impls
covering the full chain and journal causality; stage error isolation; kill switch blocks submits;
replay report numbers; supervisor restarts a failing source; metrics text; ops endpoints via
`tower::ServiceExt::oneshot` (add `tower` dev-dep) or axum test utilities.
