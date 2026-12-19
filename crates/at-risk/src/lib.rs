//! Layer 4: the deterministic risk engine and hard gatekeeper.
//!
//! [`RiskEngine`] implements [`at_core::RiskGate`]. It is the only component between LLM-derived
//! signals and real order intents, so it is pure (no I/O, no wall clock), fails closed, and
//! writes a [`at_core::CheckResult`] for every rule it applies.

#![cfg_attr(test, allow(clippy::field_reassign_with_default))]

mod breaker;
mod config;
mod engine;
mod limits;
mod plan;
mod pricing;
mod schedule;
mod sizing;
mod state;
mod trace;

pub use breaker::{istanbul_day, istanbul_week_start};
pub use config::{
    catalyst_key, venue_key, CredibilitySizing, RiskConfig, RotationTarget, StatePolicies,
    StatePolicy,
};
pub use engine::RiskEngine;
