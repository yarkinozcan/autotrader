# at-verify (Layer 2)

Semantic deduplication of raw items into events, source credibility, and event state
classification (`Rumor -> Developing -> Confirmed`, or `Debunked`). Implements
`at_core::Verifier`. Pure Rust, deterministic, no model downloads, no network.

## API

```rust
let engine = VerificationEngine::new(cfg: VerifyConfig, clock: Arc<dyn Clock>)?; // anyhow::Result
engine.process(raw_item).await?;               // Option<EventUpdate>
engine.record_outcome(event_id, accurate).await?;
engine.source_weight("x_macro:alice", SourceKind::Social)?; // monitoring
engine.active_events()?;
VerificationEngine::with_embedder(cfg, clock, Box<dyn Embedder>)?; // swap the embedder
VerifyConfig::from_toml_str(text)?;            // parses + validates a document with a [verify] table
```

Modules: `text` (folding, phrase matching), `lexicon` (bilingual concepts), `embed`
(`Embedder`, `HashingEmbedder`, `SparseVec`), `cluster` (centroids), `registry`,
`credibility` (Beta + noisy-OR), `state` (pure transition function), `engine`, `config`.

## Config (`[verify]`, example in `config/examples/verify.toml`)

`window_hours` 72, `similarity_threshold` 0.25, `denial_similarity_threshold` 0.25,
`repeat_similarity` 0.95, `confirm_min_weight` 0.85, `developing_min_credibility` 0.6,
`prior_strength` 20, `denial_cues`, `max_active_events` 5000, `archive_days` 30,
`[verify.kind_defaults]`, `[[verify.sources]]` `{id, credibility, tier, syndication_group?, can_confirm}`,
optional `[[verify.concepts]]`. Validation fails the constructor on out-of-range values,
duplicate source ids, or `can_confirm` on a tier other than `official`/`primary_agency`.

## How it works

1. **Folding**: Turkish-aware lowercase (`I->ı`, `İ->i`), diacritics folded, punctuation removed.
2. **Embedding**: folded `title + first 600 body chars`, stop words removed; features are word
   unigrams, a 5-char stem per long word (`artirimina`/`artirildi` -> `artir`), bigrams, char 3-5
   grams (per word, weight 0.12) and *concept* features (weight 3.0),
   FNV-1a hashed into 2^16 buckets, `1 + ln tf`, L2-normalised sparse vector.
   Concepts are a small bilingual lexicon (`faiz*`/`rate*` -> `rate`, `artir*`/`hike*` -> `hike`,
   `tcmb`/`central bank*` -> `central_bank`, ...). They are what lets "TCMB faiz artırımına gidecek"
   and "TCMB expected to hike interest rates" land in one event.
3. **Clustering**: best cosine against the centroids of events active in the last `window_hours`
   (sliding on last activity); attach if >= threshold, else new event. Ties go to the oldest event.
4. **Exact repeats**: same `source_id` and cosine >= 0.95 against a recent member -> `Ok(None)`.
5. **Credibility**: Beta(alpha, beta) per full `source_id`, prior from the registry
   (exact id, then prefix before `:`, then per-kind default). `record_outcome` updates every
   supporter; sources that *denied* the event get the opposite update. Second call per event is
   ignored; events leaving the window stay recordable for `archive_days`.
6. **Independence**: noisy-OR over groups; a group is the `syndication_group`, otherwise the
   *source family* (registry id / part before `:`). Deliberate deviation from "source id":
   five accounts under `x_macro:` count once, so a burst of cheap accounts cannot fake corroboration.
7. **State machine** (`state.rs`): Debunked (official denial) > Confirmed (`can_confirm` source,
   weight >= 0.85, no denial cue) > Developing (>= 2 groups and credibility >= 0.6) > Rumor.
   Monotonic up the ladder, Debunked terminal.
8. **Denials**: cue words (`denial_cues`) are *stripped before embedding*, so a denial is matched
   on the claim it denies, and detected on the folded text. An official (`can_confirm`) denial
   debunks. A denial from a non-confirming source never supports the event (no corroboration, no
   state change, returns `None`). An official denial matching no event creates a Debunked event so
   a late-arriving rumor is swallowed.

## Measured similarities (default embedder, `tests/similarity.rs`)

| set | pairs | range |
|---|---|---|
| paraphrased headlines, EN and TR (same language) | 16 | 0.562 .. 0.915 |
| paraphrased full articles (title + 600 chars) | 4 | 0.606 .. 0.752 |
| cross-language headlines (TR vs EN, via lexicon) | 4 | 0.684 .. 0.791 |
| unrelated headlines | 9 | 0.000 .. 0.003 |
| unrelated full articles (shared finance vocabulary) | 4 | 0.002 .. 0.169 |
| same topic, *different* claim (hike vs cut, TCMB vs Fed, ECDSA vs RSA) | 3 | 0.748 .. 0.943 |
| `scenarios/news.jsonl`: TR rumor vs EN article of the same hike story | 2 | 0.28 .. 0.32 |
| same scenario: TR rumor vs official TR "Politika faizi 250 baz puan artırıldı" | 2 | 0.43 .. 0.47 |
| same scenario: unrelated stories | all other | <= 0.09 |

**Default threshold 0.25**: 0.08 above the worst unrelated article pair and 0.03+ below the
weakest real-world cross-language article pair of the scenario. The first version (char-gram
heavy, concepts weight 1.2, threshold 0.20) fragmented the TCMB hike story into three events
because a Turkish rumor and an English article share almost no words; fixes: concept features
now dominate char grams, a stem feature handles Turkish agglutination, the lexicon gained policy
rate / basis points / meeting / rumor-source / bond-fund vocabulary. Tests in
`tests/similarity.rs` and `tests/scenario.rs` (the replay scenario must form exactly the intended
events) gate this. `window_hours` is now 72 because a rumor-to-official-decision story spans days
and the window slides on last activity.

## Known limits

- **Opposite or different claims about the same topic cluster together** (0.75-0.94 above; the stronger lexicon made this worse): the
  embedder sees topic overlap, not polarity or the acting entity. "Fed to hike" can join a TCMB
  hike event; "hike" and "cut" headlines can merge. This is the largest limitation; mitigation
  needs entity/negation-aware matching or an LLM check and is not attempted here.
- Cross-language matching works only through the lexicon (curated, ~25 concepts); texts about
  topics outside it match only on shared tokens (tickers, names, numbers).
- Denial detection is cue-based on folded text: paraphrased denials without a cue are missed
  (state stays up), and a cue word in an unrelated sentence of an official item can debunk a
  matching event (fails toward lower exposure).
- Debunked is terminal: a genuine later official announcement matching a debunked event inside
  the window is absorbed by it (no update). It becomes a fresh event only after the window.
- Events are matched on a centroid; long-running events drift and may swallow neighbours.
- State is in memory only; a restart loses events, credibility learning and archive. The
  journal (at-platform) is the record; persisting `CredibilityBook` is future work.
- Event/skip rules: `Ok(None)` is also returned for content-free items (no non-stop-word
  features) and for same-group items that change neither state nor independent-group count.
- `first_seen`/`last_updated` use the injected clock at processing time, not `published_at`.
