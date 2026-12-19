# Requests for at-core (none blocking; all worked around locally)

1. **Document `BrokerAck::fills` semantics.** at-exec treats them as *cumulative for the order* (a repeated
   `place`/`poll_order` returns all fills so far) and books only the unseen suffix. Please state this in the doc
   comment so future live adapters follow it.
2. **`ReconcileReport` cash.** There is no field for a cash mismatch; at-exec sets `ok = false` and describes it in
   `detail`. Optional: add `ledger_cash: f64, broker_cash: f64`.
3. **`Order`/`BrokerAdapter` urgency.** Paper slippage for urgent orders keys off `OrderType::Ioc` because `Order`
   carries no urgency. Optional: add `urgency` to `Order`.
