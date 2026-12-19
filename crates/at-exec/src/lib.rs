//! Layer 5: execution.
//!
//! * [`StandardCalendar`] implements [`at_core::MarketCalendar`] (BIST, TEFAS, crypto, spot gold/FX, CME Globex).
//! * [`PaperBroker`] implements [`at_core::BrokerAdapter`] with simulated fills against cached quotes.
//! * [`ExecutionEngine`] implements [`at_core::Executor`]: routing, scheduling, TWAP, order state machine,
//!   ledger, reconciliation and the live-trading lock.
//!
//! This milestone is paper-trading only: no live broker adapter exists, and the engine refuses to
//! start with one unless the live lock is explicitly opened (see [`live_lock`]).

pub mod calendar;
pub mod config;
pub mod engine;
pub mod ledger;
pub mod live_lock;
pub mod paper;
pub mod state_machine;
pub mod twap;

pub use calendar::StandardCalendar;
pub use config::{CalendarConfig, ExecConfig, ExecMode, PaperConfig};
pub use engine::{EnvLookup, ExecutionEngine};
pub use ledger::{Ledger, LedgerError, LedgerPosition};
pub use live_lock::{check_live_lock, LiveLockError, LIVE_ACK_ENV, LIVE_ACK_VALUE};
pub use paper::PaperBroker;
pub use state_machine::{can_transition, transition, IllegalTransition};

/// A price usable for trading: finite and strictly positive.
pub(crate) fn valid_price(p: f64) -> bool {
    p.is_finite() && p > 0.0
}
