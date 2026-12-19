# Requests to at-core (none blocking; all worked around locally)

1. **Reserved cash in `PortfolioSnapshot`.** The snapshot carries `open_orders: u32` only, so the risk
   engine cannot reserve cash for pending/scheduled buys. Suggest `reserved_cash: f64` (cash committed to
   open buy orders at their limit prices) so `cash - reserved_cash` can be used for sizing.
   Workaround: buys are sized against `cash - cash_reserve_fraction * equity`, counters limit the rate.
2. **`Asset::round_qty` float noise.** `3 * 0.1` yields `0.30000000000000004`, which can exceed a cap of
   `0.3`. Workaround: `sizing::round_within` strips noise to 10 decimals and steps down a lot if still above the cap.
3. **`TradingMode` severity ordering.** `Normal < ReduceOnly < Halted` is needed by the breaker logic;
   deriving `PartialOrd, Ord` on the enum would replace the local `mode_rank`. Cosmetic.
