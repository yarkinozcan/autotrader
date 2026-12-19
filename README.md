# autotrader

Event-driven trading system: it reads news, rumors and research; groups them into events with a
verified state (rumor, developing, confirmed, debunked); asks Claude what the event means for a
portfolio of BIST equities, TEFAS funds, gold, crypto and FX; and lets a deterministic risk engine
decide what, if anything, to trade.

**This build trades paper only.** There is no live broker adapter. The execution engine refuses
any live adapter unless the config says `mode = "live"` *and* the environment sets
`AUTOTRADER_LIVE_ACK=I_ACCEPT_REAL_MONEY_RISK`. Nothing here is investment advice, and nothing
here shows that the strategy makes money. The replay harness exists so you can find out.

## Layout

| Crate | Layer | What it does |
|---|---|---|
| `at-core` | contracts | Shared types, stage traits, clock, market data cache, HTTP abstraction, test fixtures |
| `at-ingest` | 1 | RSS, arXiv, GitHub advisories, generic JSON APIs (KAP, vendors), Telegram bot, X, Reddit, replay; price feeds |
| `at-verify` | 2 | Turkish-aware dedup into events, learned source credibility, state machine incl. DEBUNKED |
| `at-reason` | 3 | Exposure graph (`config/graph.toml`), Claude triage / specialist / devil's-advocate calls, priced-in check |
| `at-risk` | 4 | The gatekeeper: state-based sizing, caps, cooldowns, rotation, calendars, breakers, debunk unwinds |
| `at-exec` | 5 | Market calendars, paper broker, order state machine, TWAP, ledger, reconciliation, live lock |
| `at-platform` | ops | Hash-chained SQLite journal, audit trace, pipeline, supervisor, replay, kill switch, alerts, ops API |
| `at-app` | binary | Config composition, wiring, CLI (`autotrader`) |

Each crate has its own README with its config keys and known limits. The design and the review
findings are in the "Autotrader architecture review and implementation plan" doc; the
agent-facing build spec is `docs/IMPLEMENTATION_PLAN.md`.

## Build and test

```sh
cargo build --release
cargo test --workspace          # ~500 tests incl. property tests and the scenario acceptance test
cargo clippy --workspace --all-targets -- -D warnings
```

Requires a recent stable Rust (developed and tested on 1.97). No OpenSSL; TLS is rustls.

## Run

```sh
# Validate a config and build every component without trading
./target/release/autotrader check-config -c config/autotrader.toml

# Acceptance replay: three scripted scenarios on a simulated clock (synthetic prices)
python3 scripts/gen_scenarios.py scenarios      # regenerates scenarios/*.{csv,jsonl}
./target/release/autotrader replay -c config/replay.toml --report data/replay/report.json

# Audit: everything that led to any order, fill, signal or event
./target/release/autotrader trace --journal data/replay/<run>.sqlite <uuid>
./target/release/autotrader verify-journal --journal data/replay/<run>.sqlite

# Live paper trading (Ctrl-C to stop); ops API on 127.0.0.1:9184 (/health, /metrics, /trace/:id, POST /halt)
ANTHROPIC_API_KEY=... ./target/release/autotrader run -c config/autotrader.toml

# Kill switch: any running process halts at its next tick. Resuming requires a restart.
./target/release/autotrader halt --data-dir data --reason "manual stop"
./target/release/autotrader resume --data-dir data
```

**Free local AI (default in `config/autotrader.toml`):** install Ollama, run `ollama pull qwen3:14b`,
then check the connection with `autotrader test-llm -c config/autotrader.toml`. Compare it with the
keyword model on the scenarios with `autotrader replay -c config/replay-ollama.toml`.

To use Claude instead of the offline rule-based model, set `[reasoning.llm] provider = "anthropic"`
and export `ANTHROPIC_API_KEY`. The rule-based model is crude and exists for tests and offline runs.

## Before paper results mean anything

- Replace `FUND_MM` / `FUND_LTB` with real TEFAS codes and give every asset a real price feed
  (`json_ticker` or `replay_csv` with recorded data). The `simulated` feed is for smoke tests only.
- Verify every ingest URL marked `VERIFY BEFORE USE` against the vendor's current docs and terms.
- Add this year's religious holidays and BIST half days to `[execution.calendar]`.
- Judge results only on events after the model's training cutoff, and against a no-LLM baseline.

## Docker

```sh
docker build -t autotrader .
docker run --rm -v "$PWD/data:/app/data" -e ANTHROPIC_API_KEY autotrader run -c config/autotrader.toml
```
