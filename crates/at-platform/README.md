# at-platform

Operations layer: wires the five layers together through trait objects, journals every message in a
tamper-evident SQLite log, supervises the live loop, replays history deterministically, and exposes
a small ops HTTP API. Depends on `at-core` only.

## Public API

```rust
let parts = PipelineParts { verifier, reasoner, risk, executor, sources, feeds, market_data,
                            clock, journal, notifiers, http };           // all Arc<dyn ...>
let pipeline = Arc::new(Pipeline::new(parts, PlatformConfig::default())?);

pipeline.tick().await;                                   // one full pass (feeds, sources, stages, housekeeping)
pipeline.clone().run(shutdown_rx).await?;                // live loop (watch::Receiver<bool>)
pipeline.run_replay(sim_clock, from, to, step).await?;   // -> ReplayReport (clock must be the pipeline's own)
pipeline.halt("reason").await;                           // kill switch
at_platform::serve(pipeline.clone(), shutdown_rx).await?;// ops API on cfg.ops_bind
let app = at_platform::router_with_token(pipeline, None);// axum Router, for embedding/tests
```

Also public: `Journal` (`open`, `open_in_memory`, `append`, `get`, `children`, `trace`, `range`, `tail`,
`head`, `verify_chain`), `KillSwitch` (+ `KillSwitch::resume_file` for the CLI), `Notifier` with
`LogNotifier` / `TelegramNotifier` / `WebhookNotifier`, `Metrics`, `spawn_supervised`.

## Data flow and failure handling

`RawItem -> Verifier -> EventUpdate -> {RiskGate.on_event_update | Reasoner -> Signal -> RiskGate.evaluate}
-> RiskDecision -> Executor.submit -> Order/Fill`, then `Executor.on_tick`, `snapshot`, `RiskGate.on_snapshot`.

* **Journal first.** Every message is appended before it is acted on. If the append fails the item is
  dropped; 3 consecutive failures engage the kill switch.
* **Isolation.** Each stage call runs under a panic catch and a timeout (`stage_timeout_secs`). A failure
  is counted, journaled as an `Alert` linked to the offending ids, notified (rate-limited per
  stage+kind, `alert_rate_limit_secs`) and the pipeline carries on with the next item.
* **Fresh snapshot per signal**, so an earlier fill changes the next evaluation.
* **A `Rejected` decision never submits**, even if the gate attached intents.
* Execution outcomes without orders (Scheduled/Expired/...) are journaled as Info alerts so the audit
  trail has no gaps; Rejected/Failed reports alert.

## Journal and audit trace

Tables `journal` (hash-chained rows) and `journal_keys` (id/alias/parent index). Triggers abort
UPDATE/DELETE on both. `hash = sha256(frame(prev) | frame(kind) | frame(at) | frame(id) | frame(payload))`
(length-prefixed framing; slightly stronger than the plan's `prev|kind|payload`: timestamp and id are
covered too). `verify_chain()` recomputes hashes, checks `prev_hash` links, payload/kind/id
consistency, and that the key index matches the payload. `trace(id)` accepts a primary id or an alias
(event id, intent id) and returns ancestors down to raw items, the matches, and descendants up to fills.

## Kill switch

Active if `<data_dir>/KILL` exists or `activate`/`halt`/`POST /halt` ran. Activation writes the file
(survives restarts), sets the risk gate to `Halted`, raises a Critical alert, blocks every submit and
stops calling `Executor::on_tick`. There is no resume endpoint and no in-process resume: delete the
file and restart (CLI-only, `KillSwitch::resume_file`).

## Ops API (default `127.0.0.1:9184`)

`GET /health` (200 / 503 if last tick older than 3x `tick_interval_secs`), `GET /metrics`,
`GET /trace/{id}`, `GET /journal?kind=&limit=` (newest first selected, returned ascending, max 1000),
`POST /halt` (`{"reason": "..."}` optional). Non-loopback binds are refused unless `ops_token_env` is
set; then every route except `/health` needs `Authorization: Bearer <token>`.

## Config (`[platform]`, see `config/examples/platform.toml`)

`data_dir`, `journal_path`, `tick_interval_secs` (5), `reconcile_secs` (300), `snapshot_secs` (60),
`ops_bind`, `ops_token_env`, `channel_capacity`, `stage_timeout_secs` (120), `alert_after_failures` (5),
`backoff_initial_secs` (1), `backoff_max_secs` (300), `alert_rate_limit_secs` (300),
`notify_timeout_secs`, and `[platform.notifiers.{log,telegram,webhook}]` with `enabled`, `min_severity`
and `*_env` names for secrets. Enabled notifiers with unset env vars fail at start-up.

## Known limits

* **Tail truncation is undetectable** from the database alone; anchor `Journal::head()` externally.
  A root user with file access can also rebuild the whole chain; this is tamper-*evident*, not proof.
* **Trace over-inclusion:** `TraceKeys` only links a signal to its event id, so a signal's ancestry
  includes every earlier update of that event and an event's descendants include all later signals.
* SQLite calls are short blocking calls made directly from async code (std `Mutex`); the HTTP API uses
  `spawn_blocking`. `verify_chain` holds the connection for its whole run - run it off-peak.
* A stage timeout drops the future; a timed-out `Executor::submit` may have reached the broker. The
  executor is idempotent per intent id, but the platform does not retry failed submits.
* The kill switch cannot cancel resting broker orders (no such method on `Executor`), see
  `CORE_REQUESTS.md`. While halted `Executor::on_tick` is skipped, so working/TWAP/TEFAS orders are
  neither released nor polled until restart.
* Queued items are dropped on shutdown (not yet journaled). Sources are polled sequentially in `tick()`
  (replay) but concurrently, per-interval, in `run()`.
* Replay per-symbol PnL infers FX factors from snapshots (1.0 for symbols never held in one) and uses
  per-tick equity samples for drawdown. The executor, sources and feeds must themselves be replay-capable
  (driven by the injected `SimClock`).
* Notifier delivery is awaited inline (bounded by `notify_timeout_secs`), so a hanging notifier delays
  the tick that raised the alert.
* The ops API has no TLS; use loopback or a reverse proxy. `ops_bind` must be a socket address (no DNS names).
