# at-ingest (Layer 1)

News, rumor and research sources (`at_core::Source`) and market data feeds
(`at_core::MarketFeed`). Every adapter takes an injected `Arc<dyn HttpClient>` and
`Arc<dyn Clock>`; nothing reads the wall clock or touches the network on its own.

## API

```rust
let cfg = IngestConfig::from_toml_str(&std::fs::read_to_string("config/app.toml")?)?; // [ingest] table
let sources: Vec<Arc<dyn Source>>     = build_sources(&cfg, http.clone(), clock.clone())?;
let feeds:   Vec<Arc<dyn MarketFeed>> = build_feeds(&cfg, http, clock)?;
```

`build_*_with_env(cfg, http, clock, &|name| ...)` takes an explicit env lookup (used by tests).
Disabled entries are skipped without touching their env vars or files. An enabled entry whose
`token_env` variable is unset/empty, or whose replay file is unreadable, fails the build with
an error naming the entry. Each adapter also has a public constructor (`RssSource::new(&cfg, &rt)`,
`TelegramBotSource::new(&cfg, token, &rt)`, ...) with `IngestRuntime::new(http, clock, &cfg)`.

## Behaviour common to all sources

- **Dedup:** bounded FIFO seen-set per source (`seen_capacity`, default 10 000) over guid / url /
  post id, falling back to an FNV-1a content hash. `replay_jsonl` uses a cursor instead.
- **Normalisation:** HTML tags, `<script>`/`<style>`/comments stripped, entities decoded once,
  control/zero-width characters removed, whitespace collapsed, body capped at `max_body_chars`
  (default 4000), title at 300. Non-ASCII (Turkish) text is untouched.
- **Stamping:** `received_at = clock.now()` (replay: the record's `at`). Output is sorted
  oldest-first by `published_at` (stable), so order is deterministic.
- **Source ids:** `<config id>` or `<config id>:<channel>` (X: username, Telegram: chat username
  or id, Reddit: subreddit).
- **Failure:** HTTP non-2xx, bad JSON/XML or a changed schema is an `Err` (never a silent empty
  result). Secrets are scrubbed from error text. State (offsets, `since_id`, seen-set) advances only
  after a response parsed successfully.
- `max_item_age_secs` (optional) drops items published longer ago than that, e.g. on a first poll.

## Config keys

See `config/examples/ingest.toml` for every key. Sources (`type`): `rss`, `arxiv`,
`github_advisories`, `json_api`, `telegram_bot`, `x_recent_search`, `reddit`, `replay_jsonl`.
Feeds: `replay_csv`, `simulated`, `json_ticker`. Unknown keys are rejected (typos fail loudly).

## Feed semantics

- `replay_csv` (no look-ahead): a bar is pushed only once it has ended (`start + duration <= now`);
  while it is in progress the quote is its open. Duration = `bar_secs`, else per symbol the
  minimum positive gap between bars (overnight/weekend gaps do not inflate it; a single-bar
  symbol uses 3600 s with a warning). Quotes = price ± `half_spread_bps`. `quote_time = "poll"`
  (default) stamps quotes with the poll time and re-stamps every known symbol each poll;
  `"bar_end"` stamps with when the information became known (bar end for a close, bar start for
  an open) and writes only changed quotes.
- `simulated`: per-symbol xorshift64* streams (`seed ^ fnv(symbol)`), Irwin-Hall normals, GBM
  step. `history_bars` ended bars are generated before the first poll so volatility lookbacks have data. A bar is released only once it has ended; the quote is the last released close.
- `json_ticker`: one URL per symbol; each poll writes a quote **and** folds the price into a
  `bar_secs` bucket bar (open/high/low/close of observations at or before `now`; quote time is clamped to `now`), because the reasoning layer's priced-in check reads bars. A symbol that
  fails is logged and skipped; the poll errors only if all symbols fail.

## Known limits

- **Placeholder vendors:** no KAP, Finnhub or exchange endpoint is hard-coded. The example config
  uses `example.invalid` URLs marked "VERIFY BEFORE USE"; endpoints, auth and JSON pointers must be
  checked against current vendor docs. `json_api` supports header auth only (no token in the query string).
- **Telegram:** bots only see channels/groups they were added to; no scraping of arbitrary channels.
  The token is part of Telegram's URL scheme (scrubbed from errors, but present in the request).
- **X:** needs paid API access; `max_results` is clamped to the API's 10..=100; rate limits surface as errors (HTTP 429), there is no backoff here (the supervisor in at-platform retries).
- **Reddit:** unauthenticated `new.json` is rate limited and may be blocked without a distinctive
  `User-Agent`; no OAuth.
- **Dedup memory is bounded:** a key evicted from the seen-set (older than the last
  `seen_capacity` distinct keys) could be emitted again if the upstream still lists it.
- **Truncation:** only the first `max_results`/page of an upstream is read; items missed between
  polls on very busy sources are not back-filled (no pagination).
- **CSV parsing** is minimal: comma-separated, optional surrounding quotes, no embedded commas.
- **Simulated feed** is bit-reproducible per platform; `exp` may differ by ~1 ulp across libm implementations.
- `json_ticker` volume is the latest value of `volume_pointer` (not accumulated); 0 if absent.
- HTML cleaning is regex-based (not a full parser): good for feed text, not a sanitizer for rendering.
