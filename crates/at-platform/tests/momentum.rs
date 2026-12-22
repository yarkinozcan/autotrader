//! Fast breakout strategy, live: buys a breakout with its own slice of the budget, sells on the
//! trailing stop, respects "Stop trading" and does not trade while the history test fails.

mod common;

use std::sync::Arc;

use at_core::testkit::sample_universe;
use at_core::Clock;
use at_platform::momentum::{BacktestSummary, Bar, MomentumConfig, MomentumSymbol};
use at_platform::momentum_live::MomentumTrader;
use common::*;

fn cfg() -> MomentumConfig {
    MomentumConfig {
        enabled: true,
        symbols: vec![MomentumSymbol {
            symbol: "BTCTRY".into(),
            pair: "BTCTRY".into(),
        }],
        budget_fraction: 0.1,
        lookback_minutes: 10,
        fast_minutes: 5,
        slow_minutes: 20,
        atr_minutes: 5,
        trail_min: 0.01,
        trail_max: 0.01,
        require_profitable_backtest: true,
        ..Default::default()
    }
}

fn passed() -> BacktestSummary {
    BacktestSummary {
        passes: true,
        verdict: "PASSED (test)".into(),
        ..Default::default()
    }
}

/// 40 finished minutes of a gentle rise ending just before now, then a breakout price now.
fn setup(h: &Harness, t: &MomentumTrader) {
    let now = h.clock.now().timestamp();
    let this_minute = now - now.rem_euclid(60);
    let hist: Vec<Bar> = (0..40)
        .map(|i| {
            let p = 100.0 + 0.05 * i as f64;
            Bar {
                t: this_minute - 60 * (40 - i),
                o: p,
                h: p,
                l: p,
                c: p,
            }
        })
        .collect();
    t.seed_bars("BTCTRY", &hist);
    // Breakout during this minute; then the minute ends.
    h.md.set_price("BTCTRY", 104.0, h.clock.now());
}

async fn breakout_minute_ends(h: &Harness, t: &MomentumTrader) {
    t.tick().await; // records the breakout price into this minute's bar
    h.advance(65);
    h.md.set_price("BTCTRY", 104.0, h.clock.now());
    t.tick().await; // the minute has ended: buy
}

#[tokio::test]
async fn buys_a_breakout_and_sells_on_the_trailing_stop() {
    let h = harness();
    let t = MomentumTrader::new(cfg(), Arc::new(sample_universe()), h.pipeline.clone());
    t.set_backtest(&passed(), h.clock.now());
    setup(&h, &t);
    breakout_minute_ends(&h, &t).await;
    let st = t.snapshot();
    let pos = st.positions.get("BTCTRY").expect("bought");
    let equity = h.pipeline.portfolio().await.unwrap().equity;
    assert!(pos.qty * 104.0 <= equity * 0.1 + 1.0, "within its slice");

    // Rises to 110, then falls 1% from the peak: sold.
    h.advance(30);
    h.md.set_price("BTCTRY", 110.0, h.clock.now());
    t.tick().await;
    assert!(t.snapshot().positions.contains_key("BTCTRY"));
    h.advance(30);
    h.md.set_price("BTCTRY", 108.8, h.clock.now());
    t.tick().await;
    let st = t.snapshot();
    assert!(st.positions.is_empty(), "sold on the stop");
    assert_eq!(st.trades.len(), 1);
    assert!(st.trades[0].pnl > 0.0, "{:?}", st.trades[0]);
    // Cooling down: no immediate re-buy.
    assert!(st.cooldown_until.contains_key("BTCTRY"));
}

#[tokio::test]
async fn no_new_trades_while_the_history_test_fails() {
    let h = harness();
    let t = MomentumTrader::new(cfg(), Arc::new(sample_universe()), h.pipeline.clone());
    t.set_backtest(
        &BacktestSummary {
            passes: false,
            verdict: "FAILED (test)".into(),
            ..Default::default()
        },
        h.clock.now(),
    );
    setup(&h, &t);
    breakout_minute_ends(&h, &t).await;
    assert!(t.snapshot().positions.is_empty());
    assert!(h.exec.submitted.lock().unwrap().is_empty());
}

#[tokio::test]
async fn stop_trading_blocks_the_strategy() {
    let h = harness();
    let t = MomentumTrader::new(cfg(), Arc::new(sample_universe()), h.pipeline.clone());
    t.set_backtest(&passed(), h.clock.now());
    assert!(h.pipeline.halt("test").await);
    setup(&h, &t);
    breakout_minute_ends(&h, &t).await;
    assert!(t.snapshot().positions.is_empty());
    assert!(h.exec.submitted.lock().unwrap().is_empty());
}
