# at-reason (Layer 3)

Turns a verified `EventUpdate` into zero or more `Signal`s: **triage** (fast model) -> **exposure-graph
propagation** -> **specialist** + **devil's advocate** (deep model) -> **quantitative priced-in check**.
`ReasoningEngine` implements `at_core::Reasoner`.

## Public API

```rust
ReasoningEngine::new(cfg: ReasonConfig, llm: Arc<dyn LlmClient>, graph: ExposureGraph,
                     universe: Arc<AssetUniverse>, md: Arc<dyn MarketData>, clock: Arc<dyn Clock>) -> Self
build_llm(cfg: &LlmConfig, http: Arc<dyn HttpClient>) -> anyhow::Result<Arc<dyn LlmClient>>
ExposureGraph::from_toml_str(src: &str, universe: &AssetUniverse) -> anyhow::Result<ExposureGraph>
ReasonConfig::validate(&self) -> anyhow::Result<()>      // call once at start-up
```

Backends (`LlmClient::complete_json`): `AnthropicClient` (Messages API, forced tool use),
`RuleBasedLlm` (offline keyword rules), `ScriptedLlm` (tests).

## Config (`[reasoning]`, `[reasoning.llm]`)

See `config/examples/reasoning.toml`. Defaults: `provider = "rule_based"` (never calls out unless you opt in),
`fast_model = "claude-haiku-5-5"`, `deep_model = "claude-sonnet-5-5"`, `api_key_env = "ANTHROPIC_API_KEY"`,
`max_calls_per_hour = 120` (a full analysis costs 3 calls), `min_impact 0.15`, `max_candidates 6`,
`min_confidence 0.35`, `max_depth 3`, `decay 0.6`.

## Pipeline and decisions

1. **Gate.** Debunked -> nothing (risk handles unwinds). `New`/`StateChanged`: skipped if `(event, state)` was already
   analysed. `Corroborated`: only if credibility rose >= 0.15 since the last analysis (a re-analysis may repeat a signal;
   the risk layer's idempotency key drops duplicates). Single-flight per event. Memory pruned after `memo_retention_hours`.
2. **Triage** returns `{relevant, catalyst, horizon, summary, seeds[{node_id, direction, strength}]}`.
3. **Propagation** over `config/graph/` (one file per section): simple paths up to `max_depth` edges,
   `impact = strength * dir * prod(sign*weight) * decay^(hops-1)`, summed per asset (clamped to +-1), top 3 paths kept.
4. **Specialist** (`geopolitics_politics` / `macro_rates` / `technology_crypto` / `generalist`, chosen by catalyst) rates each
   candidate. **Direction always comes from the graph sign**; the model can only agree or disagree.
5. **Devil's advocate** sees only the agreeing candidates and returns penalties in [0, 0.5].
6. **Priced-in** (`priced_in.rs`): `move = now/price_at(first_seen) - 1`; fraction = `clamp(move*dir/expected_move, 0, 1)`;
   z-score uses daily-log-return stdev over 30 days before `first_seen` (bars collapsed to one close per UTC day, default
   `default_daily_vol` when < 5 returns or zero variance).
7. `confidence = clamp(spec_conf * min(1, |impact|/0.5) - penalty, 0, 1) * (1 - priced_in)`; emitted if the specialist
   agrees and `confidence >= min_confidence`. `raw_confidence` in the trace is the value before the penalty and priced-in
   discount. Urgent iff horizon is Intraday, state >= Developing and catalyst is Geopolitical or Technology.

## Security design (source text is hostile)

* Article text, and any model text derived from it, is length-capped, control-stripped and HTML-escaped, and appears only
  inside `<untrusted_source_text>` (the closing tag cannot be forged). Header lines such as `event_state` are outside it.
* Closed vocabularies: seeds must be existing **non-asset** graph nodes; specialist/devil symbols must be propagated
  candidates. Both are also enforced as JSON-schema `enum`s and re-validated in code (unknown items dropped).
* Every response is deserialized into a `deny_unknown_fields` struct; wrong enums, out-of-range strength, negative
  penalties, malformed output -> no signal. Duplicate or contradictory items are dropped. A negative penalty (which
  would raise confidence) invalidates the whole answer; oversized penalties are capped, not dropped.
* Budget exhaustion, invalid output, irrelevant events: `Ok(vec![])` with a `tracing` warning. Backend failures return
  `Err` (so the platform can alert) and are not remembered, so a later update retries.
* API key read once from the env var named in config, redacted in `Debug`, never logged.

## Known limits

* **The graph is a prior, not a model.** Weights are hand-set (<= 0.8) and several edges are marked "Uncertain".
  Parallel paths are summed, which double-counts correlated channels (the clamp to +-1 bounds it). Long chains
  (3 hops) attenuate to below `min_impact`; e.g. data-center power demand reaches TUPRS only weakly, so that
  scenario seldom trades by design.
* The shipped graph covers the sample universe symbols and **fails to load if one is missing** from your universe;
  edit the asset nodes to match.
* Priced-in uses the latest quote vs the last bar close at/before `first_seen`. It does not know whether a quote is
  stale or a market was closed over the interval; missing prices count as "not priced in". Calendar days, not
  trading days, are used for volatility and elapsed time.
* Triage may only seed existing nodes, so a novel theme with no node yields nothing until the graph is extended.
* `RuleBasedLlm` is crude (keywords, English/Turkish, no negation handling beyond a few rules; contradictory matches
  cancel). It is for offline runs and tests, not for edge.
* No retries or rate-limit back-off inside `AnthropicClient`; a 429/5xx surfaces as `Err` and the update is retried only
  if the verifier produces another update. Responses use the forced-tool pattern; no extended thinking, caching or
  streaming.
* The call budget counts attempts, not tokens or cost.
* Direction of every signal is derived from the graph; the council cannot discover that an asset moves opposite to the
  graph's belief, only veto it.
