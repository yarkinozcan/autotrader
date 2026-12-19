//! Shared contracts for the autotrader workspace.
//!
//! Every other crate depends on this one and only on this one (plus at-app, which wires
//! everything). Layer crates never depend on each other.

pub mod clock;
pub mod http;
pub mod market;
pub mod models;
pub mod testkit;
pub mod traits;
pub mod universe;

pub use clock::{Clock, SimClock, SystemClock};
pub use http::{CannedHttp, HttpClient, HttpResponse, ReqwestHttp};
pub use market::{to_base, Bar, InMemoryMarketData, MarketCalendar, MarketData, Quote};
pub use models::*;
pub use traits::*;
pub use universe::{Asset, AssetClass, AssetUniverse, HedgeProxy, UniverseConfig, Venue};
