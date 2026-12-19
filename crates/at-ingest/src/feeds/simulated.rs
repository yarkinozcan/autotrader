//! Deterministic seeded geometric random walk, for soak tests and demos.
//!
//! A bar is released only once it has ended, and the quote is the last released close, so
//! nothing generated for a future time is visible.
//!
//! Randomness is a hand-written xorshift64* generator (no `rand`); normals come from the
//! Irwin–Hall sum of 12 uniforms, which uses only IEEE-exact additions. The only
//! transcendental is `exp` in the price step, so series are bit-identical on a given
//! platform and agree to ~1 ulp across platforms.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use at_core::{Bar, Clock, InMemoryMarketData, MarketFeed, Timestamp};
use chrono::Duration as ChronoDuration;

use super::{check_spread, floor_to, quote_around};
use crate::config::{SimSymbol, SimulatedConfig};
use crate::runtime::IngestRuntime;
use crate::text::fnv1a64;

const SECONDS_PER_YEAR: f64 = 365.0 * 86_400.0;
/// If a poll finds more than this many bars due (e.g. after suspend), older ones are skipped.
const MAX_CATCHUP_BARS: i64 = 10_000;

/// xorshift64* PRNG.
#[derive(Debug, Clone)]
pub struct XorShift64Star(u64);

impl XorShift64Star {
    /// Seed through splitmix64 so that nearby seeds give unrelated streams and 0 is safe.
    pub fn new(seed: u64) -> Self {
        let mut z = seed.wrapping_add(0x9E37_79B9_7F4A_7C15);
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^= z >> 31;
        XorShift64Star(if z == 0 { 0x2545_F491_4F6C_DD1D } else { z })
    }

    /// Next raw 64-bit value.
    pub fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    /// Uniform in [0, 1).
    pub fn uniform(&mut self) -> f64 {
        (self.next_u64() >> 11) as f64 / (1u64 << 53) as f64
    }

    /// Approximately standard normal (mean 0, variance 1).
    pub fn normal(&mut self) -> f64 {
        (0..12).map(|_| self.uniform()).sum::<f64>() - 6.0
    }
}

struct SymState {
    cfg: SimSymbol,
    price: f64,
    rng: XorShift64Star,
}

struct State {
    next_start: Option<Timestamp>,
    symbols: Vec<SymState>,
}

/// Simulated market data: one bar per symbol per `bar_secs`.
pub struct SimulatedFeed {
    id: String,
    interval: Duration,
    clock: Arc<dyn Clock>,
    bar_secs: i64,
    history_bars: i64,
    half_spread_bps: f64,
    state: Mutex<State>,
}

impl SimulatedFeed {
    /// Fails on an empty/duplicate symbol list, non-positive start price, negative or
    /// non-finite vol/drift, or zero bar length.
    pub fn new(cfg: &SimulatedConfig, rt: &IngestRuntime) -> anyhow::Result<Self> {
        anyhow::ensure!(
            !cfg.symbols.is_empty(),
            "simulated feed '{}': no symbols",
            cfg.id
        );
        check_spread(&cfg.id, cfg.half_spread_bps)?;
        let bar_secs = cfg.bar_secs.unwrap_or(cfg.poll_secs);
        anyhow::ensure!(
            bar_secs > 0,
            "simulated feed '{}': bar_secs must be > 0",
            cfg.id
        );
        let bar_secs = i64::try_from(bar_secs)?;
        let mut names = std::collections::BTreeSet::new();
        let mut symbols = Vec::new();
        for s in &cfg.symbols {
            anyhow::ensure!(
                names.insert(s.symbol.clone()),
                "simulated feed '{}': duplicate symbol {}",
                cfg.id,
                s.symbol
            );
            anyhow::ensure!(
                s.start_price.is_finite() && s.start_price > 0.0,
                "simulated feed '{}': {} start_price must be > 0",
                cfg.id,
                s.symbol
            );
            anyhow::ensure!(
                s.vol.is_finite() && s.vol >= 0.0 && s.drift.is_finite(),
                "simulated feed '{}': {} needs finite drift and vol >= 0",
                cfg.id,
                s.symbol
            );
            symbols.push(SymState {
                cfg: s.clone(),
                price: s.start_price,
                // Per-symbol stream: adding a symbol never perturbs the others.
                rng: XorShift64Star::new(cfg.seed ^ fnv1a64(s.symbol.as_bytes())),
            });
        }
        Ok(SimulatedFeed {
            id: cfg.id.clone(),
            interval: Duration::from_secs(cfg.poll_secs.max(1)),
            clock: rt.clock.clone(),
            bar_secs,
            history_bars: i64::from(cfg.history_bars),
            half_spread_bps: cfg.half_spread_bps,
            state: Mutex::new(State {
                next_start: None,
                symbols,
            }),
        })
    }

    fn step(&self, s: &mut SymState, start: Timestamp) -> anyhow::Result<Bar> {
        let dt = self.bar_secs as f64 / SECONDS_PER_YEAR;
        let sig = s.cfg.vol * dt.sqrt();
        let z = s.rng.normal();
        let open = s.price;
        let close = open * ((s.cfg.drift - 0.5 * s.cfg.vol * s.cfg.vol) * dt + sig * z).exp();
        anyhow::ensure!(
            close.is_finite() && close > 0.0,
            "simulated price for {} left the finite range",
            s.cfg.symbol
        );
        let high = open.max(close) * (1.0 + (sig * 0.5 * s.rng.uniform()).min(0.5));
        let low = open.min(close) * (1.0 - (sig * 0.5 * s.rng.uniform()).min(0.5));
        let volume = 1_000.0 * (1.0 + s.rng.uniform());
        s.price = close;
        Ok(Bar {
            symbol: s.cfg.symbol.clone(),
            start,
            open,
            high,
            low,
            close,
            volume,
        })
    }
}

#[async_trait]
impl MarketFeed for SimulatedFeed {
    fn id(&self) -> &str {
        &self.id
    }

    fn poll_interval(&self) -> Duration {
        self.interval
    }

    async fn poll(&self, sink: &InMemoryMarketData) -> anyhow::Result<usize> {
        let now = self.clock.now();
        let step = ChronoDuration::seconds(self.bar_secs);
        let mut st = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let mut next = match st.next_start {
            Some(n) => n,
            None => floor_to(now, self.bar_secs) - step * i32::try_from(self.history_bars)?,
        };
        // Skip ahead (keeping the price path) rather than generating an unbounded backlog.
        let due = (now - next).num_seconds().div_euclid(self.bar_secs);
        if due > MAX_CATCHUP_BARS {
            next += step * i32::try_from(due - MAX_CATCHUP_BARS)?;
        }
        let mut written = 0usize;
        // A bar is released only once it has ended (`start + step <= now`): its close is a
        // price generated for a time at or before `now`.
        while next + step <= now {
            for s in st.symbols.iter_mut() {
                sink.push_bar(self.step(s, next)?);
                written += 1;
            }
            next += step;
        }
        st.next_start = Some(next);
        for s in &st.symbols {
            sink.update_quote(quote_around(
                &s.cfg.symbol,
                s.price,
                self.half_spread_bps,
                now,
            ));
            written += 1;
        }
        Ok(written)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prng_is_deterministic_and_in_range() {
        let mut a = XorShift64Star::new(7);
        let mut b = XorShift64Star::new(7);
        let mut c = XorShift64Star::new(8);
        let xs: Vec<u64> = (0..5).map(|_| a.next_u64()).collect();
        assert_eq!(xs, (0..5).map(|_| b.next_u64()).collect::<Vec<_>>());
        assert_ne!(xs[0], c.next_u64());
        let mut r = XorShift64Star::new(0);
        for _ in 0..1000 {
            let u = r.uniform();
            assert!((0.0..1.0).contains(&u));
        }
    }

    #[test]
    fn normal_has_roughly_unit_moments() {
        let mut r = XorShift64Star::new(1);
        let n = 20_000;
        let xs: Vec<f64> = (0..n).map(|_| r.normal()).collect();
        let mean = xs.iter().sum::<f64>() / n as f64;
        let var = xs.iter().map(|x| (x - mean).powi(2)).sum::<f64>() / n as f64;
        assert!(mean.abs() < 0.05, "mean {mean}");
        assert!((var - 1.0).abs() < 0.05, "var {var}");
    }
}
