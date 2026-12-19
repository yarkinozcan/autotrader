# at-exec (Layer 5: execution)

Paper-trading milestone. Implements `Executor` (`ExecutionEngine`), `BrokerAdapter` (`PaperBroker`)
and `MarketCalendar` (`StandardCalendar`) from `at-core`. **No live broker adapter exists.**

## Public API

```rust
StandardCalendar::new(cfg: CalendarConfig) -> anyhow::Result<Self>
PaperBroker::new(cfg: PaperConfig, universe: Arc<AssetUniverse>, md: Arc<dyn MarketData>,
                 calendar: Arc<dyn MarketCalendar>, clock: Arc<dyn Clock>) -> Self
ExecutionEngine::new(cfg: ExecConfig, adapters: Vec<Arc<dyn BrokerAdapter>>, universe, md, calendar, clock)
                 -> anyhow::Result<Self>              // reads AUTOTRADER_LIVE_ACK from the process env
ExecutionEngine::new_with_env(.., env: EnvLookup)      // injectable env lookup (tests)
```
Extras: `engine.realized_pnl()`, `fees_paid()`, `order(id)`, `orders_for_intent(id)`;
`PaperBroker::{fail_next, place_attempts, cash_now, position_qty, force_cash, force_position}` (test hooks).

## Config (`config/examples/execution.toml`, table `[execution]`)

`mode` (paper|live), `starting_cash`, `twap_threshold`, `twap_slices`, `twap_interval_secs`, `max_retries`,
`retry_backoff_ms`, `qty_tolerance`, `cash_tolerance`, `[execution.calendar]` (`bist_holidays`, `half_days`,
`tefas_cutoff`), `[execution.paper]` (`starting_cash`, `fee_bps` per venue, `default_fee_bps`, `half_spread_bps`,
`slippage_bps`, `urgent_extra_slippage_bps`, `max_quote_age_secs`). Unknown keys are rejected.
`execution.starting_cash` and `execution.paper.starting_cash` must match, otherwise `reconcile()` reports a cash mismatch.

## Behaviour

* **Live lock** (`live_lock.rs`): construction fails if any adapter `is_live()` unless `mode = "live"` AND
  `AUTOTRADER_LIVE_ACK == "I_ACCEPT_REAL_MONEY_RISK"` (exact match).
* **Routing**: first adapter whose `venues()` contains the asset's venue. Idempotent on intent id (a repeat submit
  returns the current status with empty `orders`/`fills` so consumers never double-count).
* **Scheduling**: `release = calendar.next_open(venue, max(now, not_before))`; later than now -> `Scheduled`, released by
  `on_tick`. Cannot run before `expires_at` -> `Expired`. TEFAS after cut-off is therefore held by the engine until
  09:00 next business day, then placed, then filled at the following NAV.
* **Order types**: urgent -> IOC at `limit_price` (Market without one); normal -> Limit (Market without limit);
  normal and notional > `twap_threshold` -> TWAP: a parent order (never sent to a broker) plus `twap_slices` children
  `<intent_id>-<n>`, one per `twap_interval_secs`, only while the venue is open. A rejected/failed slice cancels the rest
  (fail closed; no catch-up for partially filled slices). TEFAS: Limit/Market only, no IOC, no TWAP.
* **Retries**: `1 + max_retries` attempts per placement (idempotent client order id), backoff `retry_backoff_ms * 2^n`
  (capped 30 s) slept via `tokio::time::sleep` only when > 0; then the order is `Rejected` and the intent `Failed`.
* **Fills**: every broker fill is validated (finite positive price/qty, non-negative fee, not above remaining qty, FX
  available). An invalid fill is **not** booked; the order is Rejected (Cancelled if already partly filled).
* **Ledger**: weighted-average positions (signed), cash, realized PnL (base ccy, fill-time FX, before fees), fees,
  `EventExposure` per (event, symbol). `snapshot()` marks to market; missing quote/FX falls back to the last mark.
* **Expiry**: `on_tick` polls first, then cancels unfinished non-TEFAS orders past `expires_at` (-> `Expired`); a failed cancel
  is retried next tick. Accepted TEFAS orders are never expired (they are committed to the next NAV).
* **Reconcile**: ledger vs sum of adapters' positions (`qty_tolerance`) and cash (`cash_tolerance`). Adapter errors,
  NaN, and cash differences make `ok = false` (cash is described in `detail`, not in `mismatches`).

### Order state transitions

| from | allowed to |
|---|---|
| New | Submitted, Cancelled, Rejected, Expired |
| Submitted | PartiallyFilled, Filled, Cancelled, Rejected, Expired |
| PartiallyFilled | PartiallyFilled (more fills), Filled, Cancelled, Expired |
| Filled / Cancelled / Rejected / Expired | none |

When a broker answers `New` with a later state the engine inserts the implicit `New -> Submitted` hop. Illegal
transitions are logged and surfaced in the report detail; they never panic.

### Paper broker fill model

Buy at ask / sell at bid (else last/mid +/- `half_spread_bps`), then adverse `slippage_bps` (+ `urgent_extra_slippage_bps`
for IOC). Fee = `fee_bps` of base notional. Complete fills only. Market/IOC need an open venue and a quote no older than
`max_quote_age_secs`. IOC outside its limit -> Cancelled. Limit outside -> rests, re-evaluated at each `poll_order`.
No shorting, no leverage (rejections "insufficient position"/"insufficient cash"). TEFAS: Submitted, filled by
`poll_order` once the NAV of the order's trading day (cut-off rule) is available, i.e. the next business day open, at the
then-current quote with no spread/slippage. `BrokerAck::fills` is cumulative per order.

## Known limits

* Religious holidays and BIST half days are **not** built in: copy them from the official Borsa Istanbul calendar
  into config. Fixed-date holidays are listed for 2026-2027 only. No CME holiday calendar. BIST auctions count as closed.
  TEFAS cut-off is not shortened on half days. `next_open` gives up after 400 days (returns `at + 1 day`, logged).
* One engine-wide async mutex serialises submit/tick/reconcile and is held during broker calls and retry sleeps.
* A placement that timed out at a real broker but was eventually accepted is reported `Failed`; only `reconcile()` would
  reveal it. Idempotent client order ids make retrying the same order safe.
* Single book: with several adapters, reconcile compares the ledger with the *sum* of adapter cash/positions.
* `Order` has no urgency field; the paper broker treats IOC as "urgent" for the extra slippage.
* Realized PnL ignores FX movement between entry and exit. Finished intents/orders stay in memory (needed for idempotency);
  the journal in at-platform is the durable record.
* No partial fills or market impact in the paper broker; limit orders never queue behind others.
* `open_orders` in snapshots = unfinished non-parent orders + scheduled intents.

## Updates after the end-to-end replay

* **TEFAS orders are always Market (NAV) orders with `limit_price = None`** (the next NAV is unknown at placement);
  the report detail notes when an intent's limit was not applicable.
* **Rotate dependency:** a Rotate whose `decision_id` has a Reduce in this engine waits (reported `Scheduled`) until every
  such Reduce is finished. It is then scaled by the filled fraction of the Reduce notional (`qty * reference_price`),
  rounded with `Asset::round_qty`, and sent; if nothing filled (or it rounds to 0) it is `Rejected` with
  "parent reduction did not fill". Its expiry window (`expires_at - max(not_before, created_at)`) starts at that moment.
  Rotates without a Reduce in the engine behave as before.
* **Expiry vs. accepted orders:** a TEFAS intent whose order the broker holds is never reported `Expired` (and no
  "intent expired" note); its status follows the order. Only intents that never reached a broker expire on their own.
