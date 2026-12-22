# autotrader

Event-driven trading system: it reads news, rumors and research; groups them into events with a
verified state (rumor, developing, confirmed, debunked); asks a language model (by
default a free local one, via Ollama) what the event means for a portfolio of BIST equities, US
stocks and ETFs, gold, crypto and FX; and lets a deterministic risk engine
decide what, if anything, to trade.

**This build trades paper only.** There is no live broker adapter. The execution engine refuses
any live adapter unless the config says `mode = "live"` *and* the environment sets
`AUTOTRADER_LIVE_ACK=I_ACCEPT_REAL_MONEY_RISK`. Nothing here is investment advice, and nothing
here shows that the strategy makes money. The replay harness exists so you can find out.

## Current status (22 December 2026)

A personal project. It runs as a Windows desktop app on the author's PC with play money and real
web data.

**Working**

* News from RSS, Bluesky and Telegram, deduplicated into events with learned source trust.
* Local AI analysis (Ollama `qwen3:14b`) over a sectored news-to-asset map that keeps learning
  from measured price moves.
* Deterministic risk engine, paper broker, restart-safe waiting trades, hash-chained journal.
* Dashboard: balance, profit and loss, holdings, news, trades, map learning, fast strategy,
  game mode and Stop trading.

**Tested, and not shown to make money**

* Scenario replay (synthetic prices): **-3.86%**, 5 approved ideas, 9 fills.
* Fast breakout strategy, 30-day test on BtcTurk minute data: **-31.49%** after costs (412 trades;
  holding the same coins: -17.81%). It therefore places no orders; it retests daily.

**Known limits**

* No live broker adapter. Real-money trading is not possible with this build.
* BIST prices are about 15 minutes delayed and come from an unofficial Yahoo endpoint.
* US stocks and ETFs need free Alpaca keys; X needs a paid or credit-based token.
* No shorting, so bearish ideas on assets that are not held are not traded.
* Some stories arrive when no fresh quote exists; the idea waits up to 30 minutes, then is dropped.

**Ideas not started:** a long-history pattern study (2010 onwards, with a holdout period), a
deposit-interest benchmark line on the dashboard, KAP as a source, all of BIST100.

## Quick start (Windows)

1. Install [Rust](https://rustup.rs) (with the Visual Studio C++ build tools it asks for) and
   [Ollama](https://ollama.com), then run `ollama pull qwen3:14b`. The author uses a 16 GB GPU.
2. Clone this repository into a folder named `autotrader`, inside a parent folder you keep:

       git clone <this repository's URL> autotrader

3. Copy the files in `autotrader\windows\` into that parent folder and double-click `install.bat`.
   The first build takes several minutes.
4. Open the **Autotrader** desktop icon (or http://127.0.0.1:9184/).

Optional keys are set with `setx` as Windows environment variables (`ALPACA_KEY_ID`,
`ALPACA_SECRET_KEY`, `TG_API_ID`, `TG_API_HASH`, `X_BEARER_TOKEN`). Never commit them, or
anything in `data/`.

The desktop app uses `config/live-paper.toml`.

## Layout

| Crate | Layer | What it does |
|---|---|---|
| `at-core` | contracts | Shared types, stage traits, clock, market data cache, HTTP abstraction, test fixtures |
| `at-ingest` | 1 | RSS, arXiv, GitHub advisories, generic JSON APIs (KAP, vendors), Telegram bot, X, Reddit, replay; price feeds |
| `at-verify` | 2 | Turkish-aware dedup into events, learned source credibility, state machine incl. DEBUNKED |
| `at-reason` | 3 | Exposure graph (`config/graph/` (one file per section)), Claude triage / specialist / devil's-advocate calls, priced-in check |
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
cargo test --workspace          # 567 tests at the last full run, incl. property tests and the scenario acceptance test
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

# Live paper trading (Ctrl-C to stop); dashboard and ops API on 127.0.0.1:9184
./target/release/autotrader run -c config/live-paper.toml

# Kill switch: any running process halts at its next tick. Resuming requires a restart.
./target/release/autotrader halt --data-dir data --reason "manual stop"
./target/release/autotrader resume --data-dir data
```

**Free local AI (default in `config/autotrader.toml`):** install Ollama, run `ollama pull qwen3:14b`,
then check the connection with `autotrader test-llm -c config/autotrader.toml`. Compare it with the
keyword model on the scenarios with `autotrader replay -c config/replay-ollama.toml`.

To use the paid Claude API instead, set `[reasoning.llm] provider = "anthropic"`
and export `ANTHROPIC_API_KEY`. There is also an offline rule-based model; it is crude and exists for tests and offline runs.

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

## Source credibility: how much each source is trusted

Every source has a starting weight in `[[verify.sources]]` (Fed/ECB 0.98, AA 0.9, BBC 0.8 … an
unknown social account 0.3). Three things build on it:

1. **The weight decides an event's state.** Several independent, trusted sources make it
   DEVELOPING or CONFIRMED; one low-weight post stays a RUMOR. Reposts in the same
   `syndication_group` count once.
2. **The weight scales trades** (`[risk.credibility_sizing]`). An event backed at or above `full_at`
   (0.9) trades at full size. At `floor` (0.3) it trades at `min_factor` (25%), linear in between.
   This is on top of the per-state caps and confidence minimums.
3. **Weights learn** (`[platform.outcomes]`). When an event is officially denied, its sources lose
   weight. When it is confirmed, they gain. Unresolved events with signals are judged by the market
   after `horizon_hours`: a move of the predicted direction and size counts as right, the opposite
   as wrong, and a small move teaches nothing. Learning is gradual (prior strength 20, so one
   verdict moves a weight by only a few points). It is saved to `<data_dir>/credibility.json`.

Inspect it at any time (it works while the app is running):

    autotrader sources -c config/live-paper.toml

Social accounts get their own weight: an item from `x_search` account `X` has id `x_search:X`. It is
looked up exactly first, then as `x_search`, then `kind_defaults.social`. See the commented
examples in `config/live-paper.toml`. To start a source over, delete its line from
`credibility.json` while the app is stopped.

## More prices: US100 via QQQ (Alpaca) and delayed BIST stocks

* **US100** is priced from the QQQ ETF using Alpaca's free real-time IEX data. Create a free
  Alpaca paper account, generate API keys, and set the Windows user environment variables
  `ALPACA_KEY_ID` and `ALPACA_SECRET_KEY`. Without them the feed is skipped (a warning in the log).
  It trades on the NYSE/Nasdaq session (`us_equity` venue, `us_holidays` in `[execution.calendar]`).
* **BIST stocks** (THYAO, ASELS, TUPRS, AKBNK) come from Yahoo Finance's unofficial chart
  endpoint, about 15 minutes delayed. Quotes carry the real trade time. With
  `delayed_venues = ["bist"]` the paper broker fills a BIST order only at the first price from
  after the order, so fills come ~15 minutes late but are never on a price the app couldn't
  have acted on. For real time, a licensed source (Matriks, a broker API) is needed.

## Desktop app (Windows)

The `windows/` folder holds the launcher. Copy its files next to `autotrader-new.zip` (the folder
that contains the `autotrader` source folder) and double-click `install.bat` once:

* The engine starts hidden when you log in, and restarts itself if it stops (`engine.ps1`).
* A new `autotrader-new.zip` is unpacked and built automatically on the next start
  (`update-now.bat` restarts right away). A failed build keeps the previous version.
* The **Autotrader** desktop icon opens the dashboard (http://127.0.0.1:9184/) in its own window:
  balance, 24 h / 7 d / 30 d / total profit or loss, holdings, allocation, prices, the news feed
  with each story's trust level and trade ideas, and recent trades.
* The play-money portfolio carries over restarts (restored from the last journaled snapshot).
* Game mode: `pause-ai.bat` pauses the local AI and frees the GPU (prices and waiting trades keep
  running); `resume-ai.bat` brings it back and it reads the news it missed (up to 6 hours old).
* Logs are in `logs\`. `resume-trading.bat` lifts a "Stop trading"; `uninstall.bat` removes
  autostart and the icon (data is kept).

## Free social sources: Bluesky and Telegram

* **Bluesky** (`type = "bluesky"`): public API, no account or key. Each account is its own source
  (`bsky:<handle>`). Prefer domain handles (`reuters.com`): only the domain's owner can use them.
* **Telegram public channels** (`type = "telegram_user"`): read with your own Telegram account
  through Telegram's official API (free). One-time setup: create an app at my.telegram.org
  (API development tools), `setx TG_API_ID ...` and `setx TG_API_HASH ...`, then run
  `telegram-login.bat` (phone number, then the code Telegram sends you; a two-step password is
  hidden as you type). The login is stored in `data/live/telegram.session.json`: anyone with that
  file can use the account, so keep it private. `telegram-logout.bat` ends the session.
  Until set up, the source is skipped with a warning.

Give each account a starting weight in `[[verify.sources]]` (`bsky:reuters.com`,
`tg:binance_announcements`); unknown ones start at the social default and learn from outcomes.

## The news-to-asset map (`config/graph/`)

One connected map, one file per section: `00_core` (rates, inflation, lira, dollar, risk
appetite, geopolitics), `10_tech_ai`, `20_energy`, `30_banks`, `40_defense_industry_consumer`,
`50_crypto`, `60_gold`. Links may cross files, so an oil shock still reaches airlines and banks
through the core. The triage step sees the allowed seed points grouped by section. Assets on the
map that a config does not trade are left out (logged at start-up), so one map serves every config.

## Learning from history (`[knowledge]`, `config/knowledge/`)

* **Episodes** (`episodes.toml`): past Turkish market events (elections, rate cuts and hikes,
  governor dismissals, political shocks) with the map points they moved. The app measures what
  each asset did afterwards from daily price history (Yahoo, cached in `<data_dir>/history`).
* **Patterns** (`patterns.toml`): beliefs such as "rate cuts weaken the lira", each tested on its
  episodes. Moves are measured beyond normal drift (minus the asset's typical move over the year
  before), so the lira's steady depreciation does not count as evidence.
* **Rules on the map**: a pattern can add links (e.g. election -> lower policy rate). Their
  weight follows the evidence: zero at 50% reliability (coin flip), full at 85%+, recent episodes
  counting more. Rechecked at each start; results in `<data_dir>/patterns-report.txt` or
  `show-patterns.bat`.
* **Episode memory for the AI**: when a story moves the same map points as past episodes, the
  specialist and devil's advocate see those episodes and what really followed.
