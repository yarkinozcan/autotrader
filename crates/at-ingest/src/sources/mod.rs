//! Layer 1 news, rumor and research sources (`at_core::Source` implementations).

pub mod arxiv;
pub mod bluesky;
pub mod common;
pub mod github;
pub mod json_api;
pub mod reddit;
pub mod replay;
pub mod rss;
pub mod telegram;
pub mod telegram_user;
pub mod x_search;

pub use arxiv::ArxivSource;
pub use bluesky::BlueskySource;
pub use github::GithubAdvisoriesSource;
pub use json_api::JsonApiSource;
pub use reddit::RedditSource;
pub use replay::ReplayJsonlSource;
pub use rss::RssSource;
pub use telegram::TelegramBotSource;
pub use telegram_user::{
    telegram_login, telegram_logout, GrammersReader, LoginPrompt, TelegramUserSource,
};
pub use x_search::XRecentSearchSource;
