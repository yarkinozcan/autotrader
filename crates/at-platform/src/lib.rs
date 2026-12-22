//! Operations layer of the autotrader: journal, pipeline wiring, live loop, replay, kill switch,
//! notifiers, metrics and the ops HTTP API.
//!
//! Depends on `at-core` only; every layer is reached through its trait object (see
//! [`PipelineParts`]). Start with [`Pipeline::new`], then [`Pipeline::run`] (live) or
//! [`Pipeline::run_replay`].

pub mod config;
pub mod dashboard;
pub mod journal;
pub mod killswitch;
pub mod live;
pub mod metrics;
pub mod momentum;
pub mod momentum_live;
pub mod notify;
pub mod ops_api;
pub mod outcomes;
pub mod pipeline;
pub mod replay;
pub mod supervisor;
pub mod trace;

pub use config::{
    LogNotifierConfig, NotifierConfig, PlatformConfig, TelegramConfig, WebhookConfig,
};
pub use dashboard::AssetInfo;
pub use journal::{ChainError, EquityBucket, Journal, JournalEntry, Trace};
pub use killswitch::KillSwitch;
pub use metrics::Metrics;
pub use notify::{build_notifiers, LogNotifier, Notifier, TelegramNotifier, WebhookNotifier};
pub use ops_api::{router, router_with_token, serve};
pub use outcomes::{OutcomeTracker, OutcomesConfig, Resolution};
pub use pipeline::{HealthStatus, Pipeline, PipelineParts, TickStats};
pub use replay::ReplayReport;
