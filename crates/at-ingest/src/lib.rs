//! Layer 1: news, rumor and research sources (`at_core::Source`) and market data feeds
//! (`at_core::MarketFeed`).
//!
//! Every adapter takes an injected `Arc<dyn HttpClient>` and `Arc<dyn Clock>`, never reads
//! the wall clock, and never returns the same item twice. Build them from an
//! [`IngestConfig`] with [`build_sources`] and [`build_feeds`].

pub mod config;
pub mod factory;
pub mod feeds;
pub mod http_util;
pub mod runtime;
pub mod seen;
pub mod sources;
pub mod text;

pub use config::{
    ArxivConfig, FeedConfig, GithubAdvisoriesConfig, IngestConfig, JsonApiConfig, JsonTickerConfig,
    QuoteTime, RedditConfig, ReplayCsvConfig, ReplayJsonlConfig, RssConfig, SimSymbol,
    SimulatedConfig, SourceConfig, TelegramBotConfig, TickerSymbol, XRecentSearchConfig,
};
pub use factory::{
    build_feeds, build_feeds_with_env, build_sources, build_sources_seeded, build_sources_with_env,
    process_env, EnvLookup,
};
pub use feeds::{JsonTickerFeed, ReplayCsvFeed, SimulatedFeed};
pub use runtime::IngestRuntime;
pub use sources::common::DEDUP_KEY;
pub use sources::{
    telegram_login, telegram_logout, ArxivSource, BlueskySource, GithubAdvisoriesSource,
    GrammersReader, JsonApiSource, LoginPrompt, RedditSource, ReplayJsonlSource, RssSource,
    TelegramBotSource, TelegramUserSource, XRecentSearchSource,
};
