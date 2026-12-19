# Requests for at-core (none blocking; worked around locally)

1. **`Executor::halt()` / `cancel_all()`** - when the kill switch fires, resting work (scheduled
   intents, TWAP slices, working broker orders, pending TEFAS orders) cannot be cancelled because the
   trait has no cancel method. at-platform currently stops calling `Executor::on_tick` while halted so
   nothing new is released, but already-working broker orders stay live. Suggested:
   `async fn cancel_all(&self, reason: &str) -> anyhow::Result<Vec<ExecutionReport>>`.
2. **Stable `TraceKeys` for `Snapshot`** - `trace_keys()` mints a new random id on every call, so the
   journal stores the id it saw at append time and cannot re-derive it when verifying. Harmless today
   (handled), but a deterministic id (e.g. from `at`) would let `verify_chain` check it too.
3. **`Signal` -> `EventUpdate` link** - a signal's only parent is the event id, so traces include all
   earlier updates of the event. A `trigger_update_id` on `Signal` would make traces exact.
