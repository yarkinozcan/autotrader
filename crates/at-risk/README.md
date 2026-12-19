# at-risk (Layer 4): deterministic risk engine

`RiskEngine` implements `at_core::RiskGate` and is the only path from LLM-derived signals to order
intents. Pure and deterministic: no I/O, no wall clock (injected `Clock`), `BTreeMap` iteration, and
every non-finite or non-positive number is rejected instead of computed with. State (mode, idempotency
keys, cooldowns, order/turnover counters, drawdown marks) sits behind one `Mutex`, held for the whole
of `evaluate`, so decisions are serialised and atomic.

## API

```rust
let engine = RiskEngine::new(cfg: RiskConfig, universe: Arc<AssetUniverse>, md: Arc<dyn MarketData>,
                             calendar: Arc<dyn MarketCalendar>, clock: Arc<dyn Clock>) -> anyhow::Result<RiskEngine>;
RiskConfig::from_toml_str(&str) -> anyhow::Result<RiskConfig>   // reads the top-level [risk] table, validates
RiskConfig::validate(&self) -> anyhow::Result<()>
engine.config() -> &RiskConfig
// RiskGate: evaluate, on_event_update, on_snapshot, mode, set_mode
```

`new` fails on an invalid config or a rotation target that is missing or not tradeable. Example config:
`config/examples/risk.toml`.

## Evaluation order (`evaluate`)

Every rule appends a `CheckResult` (name, passed, detail with the numbers used).

| # | check name(s) | rule |
|---|---|---|
| 1 | `mode`, `inputs` | Halted rejects all; ReduceOnly rejects bullish and strips non-reductions. Confidence in [0,1], equity finite > 0, base currency matches, positions finite. |
| 2 | `staleness` | age > 120 s (urgent) / 1800 s (normal) rejects; future-dated beyond the skew rejects. |
| 3 | `idempotency` | `(event_id, symbol, event_state, direction)` already acted on rejects. Keys are recorded only when intents are emitted. |
| 4 | `asset`, `quote` | known, tradeable; quote finite, > 0, uncrossed, spread <= `max_spread_fraction`, fresh (per-venue age limit while open; closed venues may use their last quote up to `max_closed_quote_age_secs`); FX quote validated the same way. |
| 5 | `state_policy` | Debunked never trades; `min_confidence`; `allow_increase`. |
| 6 | `sizing`, `sizing.cash` | Bearish on a held long: `held * max_reduce_fraction * confidence`; not held: reject. Bullish: `max_increase_weight * confidence * equity`, priced at the limit price, bought with cash minus `cash_reserve_fraction`. |
| 7 | `limits`, `limit.position_weight`, `limit.group_weight.<g>`, `limit.event_exposure`, `limit.daily_turnover`, `limit.order_rate` | Risk-adding legs are clipped to the smallest room; nothing fits = reject. |
| 8 | `cooldown` | opposite trade on the symbol within `cooldown_hours` rejects unless the event is Confirmed. |
| 9 | `rotation`, `rotation.<SYM>` | Developing+ bearish reductions rotate `fraction` of proceeds per catalyst; each buy obeys all limits and is scheduled `rotation_delay_secs` after the sale. |
| 10 | `calendar`, `hedge` | Closed venue or TEFAS after cut-off: `not_before = next_open`. With `allow_short_hedges`, Developing+, a proxy on an open venue: Hedge (sell proxy now) plus an Unwind (buy back at the reduction's `not_before`). |
| 11 | `price_protection` | limit = ref * (1 -/+ band) (urgent 3 %, normal 1 %; **Reduce/Unwind scheduled for a later open use `band_scheduled_reduce`, 10 %**; **TEFAS intents carry no limit**); expiry now + 30 min / 24 h, scheduled: `not_before + 24 h`. Quantities lot-rounded, zero dropped. |

Verdict: `Rejected` when no intent survives (reasons explain why), `Modified` when a quantity was
clipped or a secondary leg (rotation/hedge) was dropped, else `Approved`. A final mode filter re-checks
the intents against the mode as defence in depth.

`on_event_update`: Debunked only. One decision unwinds every `EventExposure` of the event (reverse side,
quantity capped at both the attribution and the current holding, normal urgency, `not_before` when the
venue is closed). Subject to mode (Halted rejects) and not repeated while a previous unwind is unexpired.
No exposure: `None`.

`on_snapshot`: day and week high-water marks on Istanbul calendar days (weeks start Monday). Drawdown
strictly above `max_daily_drawdown` / `max_weekly_drawdown` switches to `breaker_mode` and returns a
Critical alert (once per period; the breaker latches). Invalid equity also fails closed.

## Design decisions

- **Price-band asymmetry.** A reduction scheduled for a closed venue's next open must survive an opening
  gap, so it gets the wide `band_scheduled_reduce` (default 0.10) instead of the 1 % normal band; a tight
  band would leave the position on through the very crash it meant to cut. Risk-adding legs (Increase,
  Rotate, Hedge), even when scheduled, keep the tight `band_urgent` / `band_normal`.
- **TEFAS has no limit price** (`limit_price = None`): fund orders execute at the next NAV, unknown when
  placed, so a band cannot be honoured (a banded fund reduce expired unfilled after a NAV drop). The
  `price_protection` check says so. Buy sizing still adds the band as a cash cushion.
- **`rotation_delay_secs` is a minimum delay only.** at-exec holds Rotate legs until their decision's
  Reduce legs resolve and scales them by the filled fraction; that, not the delay, guarantees proceeds.

- **Risk-reducing legs are never throttled.** Reduce and Unwind skip the position/group/event/turnover/
  order-rate limits (they still count toward turnover and the order counter). A cap that blocks a sale is
  itself a risk.
- **Buys are sized at their worst case** (the limit price), so `quantity * limit_price` fits the cash and
  the limits, not just `quantity * reference`.
- **Rotation obeys the limits against a book that does not credit the reduction** (conservative), and is
  delayed so the sale fills first. Rotation buys are attributed to the event (they count toward its cap).
- **Hedge unwinds and hedges do not set the cooldown clock**; reductions, increases and rotations do.
- **Counters commit only on emitted intents.** If the platform later drops an intent (kill switch), the
  counters stay consumed: conservative.
- **Manual `set_mode` clears auto-resume ownership** and, when it re-enables trading, re-baselines the
  drawdown marks (otherwise the breaker would re-trip on the same loss). `auto_resume` never overrides an
  operator or kill-switch mode.
- **Defaults are conservative.** `StatePolicy::default()` (used for keys missing inside a present
  `[risk.state.x]` table) forbids everything; the rotation map defaults to empty; hedges are off.
- **Config knobs beyond the plan:** `max_quote_age_secs_by_venue` (TEFAS NAV is daily, so the 900 s default
  would reject every fund trade; the example config sets 36 h), `max_closed_quote_age_secs`,
  `max_spread_fraction`, `cash_reserve_fraction`, `rotation_delay_secs`, `hedge_ratio`, `max_schedule_days`,
  `max_clock_skew_secs`.

## Known limits

- Pending or scheduled buy orders do not reserve cash: the snapshot only carries `open_orders: u32`. Two
  decisions made before either fills can together exceed cash; the executor must reject the second
  (see `CORE_REQUESTS.md`).
- Sale proceeds are assumed available for rotation after `rotation_delay_secs`; TEFAS settlement lag is
  not modelled.
- Closed-venue orders are sized from the last quote; the price band protects the fill but the open can gap.
- Drawdown marks are equity-based: deposits/withdrawals look like P&L. Marks are in-memory and restart
  from the first snapshot after a process restart (the open-ended counters too: idempotency keys, cooldowns).
- TEFAS cut-off with a naive calendar falls back to probing the next UTC day; the real calendar's
  `next_open` should answer directly.
- Dust positions below `min_qty` can never be fully unwound.
- `hedge_ratio * beta` is a static notional hedge; no basis or FX-hedge modelling.
- Shorting the signalled asset is never allowed; `allow_short_hedges` only enables proxy hedges.
- Event exposure values use the snapshot's unit value (`market_value / quantity`) of the position.

## Tests

`cargo test -p at-risk`: unit tests per module (config validation, breaker, state, sizing, limits,
pricing, schedule), `tests/rules.rs` (one or more tests per rule, debunk, breakers) and `tests/props.rs`
(proptest invariants, including a guard that the generators actually reach every intent kind/verdict).
