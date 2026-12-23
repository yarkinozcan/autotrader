//! Application wiring for the autotrader binary: config composition, construction of every
//! layer, and the replay harness. `main.rs` is a thin CLI over this library.

pub mod config;
pub mod knowledge;
pub mod replay;
pub mod research;
pub mod wiring;

pub use config::{AppConfig, ReplayConfig, SeedPosition};
pub use wiring::{
    build, credibility_path, default_http, load_credibility, load_pending, pending_path,
    restore_portfolio, save_credibility, save_pending, warm_start_verifier, System,
};
