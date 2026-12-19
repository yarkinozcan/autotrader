//! Configuration for Layer 1. Parsed from the `[ingest]` table of the app config.
//!
//! Secrets never appear here: adapters that need one name an environment variable
//! (`token_env`) which the factory resolves when the adapter is built.

use std::collections::BTreeMap;
use std::path::PathBuf;

use at_core::SourceKind;
use serde::{Deserialize, Serialize};

use crate::text::TimeFormat;

fn default_true() -> bool {
    true
}
fn default_news() -> SourceKind {
    SourceKind::News
}
fn default_social() -> SourceKind {
    SourceKind::Social
}
fn default_poll_60() -> u64 {
    60
}
fn default_authorization() -> String {
    "Authorization".to_string()
}
fn default_bearer() -> String {
    "Bearer ".to_string()
}

/// Top-level `[ingest]` section.
#[derive(Deserialize, Serialize, Clone, Debug)]
#[serde(default, deny_unknown_fields)]
pub struct IngestConfig {
    /// Maximum characters kept from an item body after normalisation.
    pub max_body_chars: usize,
    /// Per-source capacity of the "already emitted" key set (oldest keys are evicted first).
    pub seen_capacity: usize,
    /// When set, items whose publication time is older than this many seconds are
    /// dropped (and remembered as seen). Guards against replaying a feed's whole history
    /// on the first poll. Items without a publication time are never dropped.
    pub max_item_age_secs: Option<u64>,
    /// Default `User-Agent` for adapters that must send one (Reddit).
    pub user_agent: String,
    /// News, rumor and research sources.
    pub sources: Vec<SourceConfig>,
    /// Market data feeds.
    pub feeds: Vec<FeedConfig>,
}

impl Default for IngestConfig {
    fn default() -> Self {
        IngestConfig {
            max_body_chars: 4000,
            seen_capacity: 10_000,
            max_item_age_secs: None,
            user_agent: "autotrader-ingest/0.1 (paper trading research)".to_string(),
            sources: Vec::new(),
            feeds: Vec::new(),
        }
    }
}

impl IngestConfig {
    /// Parse TOML text. Accepts either a document with an `[ingest]` table (the app
    /// config / example file) or a bare document holding the section's keys.
    pub fn from_toml_str(text: &str) -> anyhow::Result<Self> {
        let value: toml::Value = toml::from_str(text)?;
        let section = match value {
            toml::Value::Table(mut t) if t.contains_key("ingest") => t
                .remove("ingest")
                .unwrap_or(toml::Value::Table(Default::default())),
            other => other,
        };
        let cfg: IngestConfig = section.try_into()?;
        cfg.validate()?;
        Ok(cfg)
    }

    /// Structural checks that do not need the environment or the filesystem.
    pub fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(self.max_body_chars > 0, "ingest.max_body_chars must be > 0");
        anyhow::ensure!(self.seen_capacity > 0, "ingest.seen_capacity must be > 0");
        let mut ids = std::collections::BTreeSet::new();
        for s in self.sources.iter().filter(|s| s.enabled()) {
            anyhow::ensure!(!s.id().trim().is_empty(), "a source has an empty id");
            anyhow::ensure!(
                !s.id().contains(':'),
                "source id '{}' must not contain ':'",
                s.id()
            );
            anyhow::ensure!(
                s.poll_secs() > 0,
                "source '{}': poll_secs must be > 0",
                s.id()
            );
            anyhow::ensure!(
                ids.insert(s.id().to_string()),
                "duplicate enabled source id '{}'",
                s.id()
            );
        }
        let mut fids = std::collections::BTreeSet::new();
        for f in self.feeds.iter().filter(|f| f.enabled()) {
            anyhow::ensure!(!f.id().trim().is_empty(), "a feed has an empty id");
            anyhow::ensure!(
                f.poll_secs() > 0,
                "feed '{}': poll_secs must be > 0",
                f.id()
            );
            anyhow::ensure!(
                fids.insert(f.id().to_string()),
                "duplicate enabled feed id '{}'",
                f.id()
            );
        }
        Ok(())
    }
}

/// One `[[ingest.sources]]` entry, selected by its `type` key.
// Config is built once at startup; boxing would only obscure the public shape.
#[allow(clippy::large_enum_variant)]
#[derive(Deserialize, Serialize, Clone, Debug)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SourceConfig {
    Rss(RssConfig),
    Arxiv(ArxivConfig),
    GithubAdvisories(GithubAdvisoriesConfig),
    JsonApi(JsonApiConfig),
    TelegramBot(TelegramBotConfig),
    XRecentSearch(XRecentSearchConfig),
    Reddit(RedditConfig),
    ReplayJsonl(ReplayJsonlConfig),
    Bluesky(BlueskyConfig),
    TelegramUser(TelegramUserConfig),
}

impl SourceConfig {
    /// The configured source id.
    pub fn id(&self) -> &str {
        match self {
            SourceConfig::Rss(c) => &c.id,
            SourceConfig::Arxiv(c) => &c.id,
            SourceConfig::GithubAdvisories(c) => &c.id,
            SourceConfig::JsonApi(c) => &c.id,
            SourceConfig::TelegramBot(c) => &c.id,
            SourceConfig::XRecentSearch(c) => &c.id,
            SourceConfig::Reddit(c) => &c.id,
            SourceConfig::ReplayJsonl(c) => &c.id,
            SourceConfig::Bluesky(c) => &c.id,
            SourceConfig::TelegramUser(c) => &c.id,
        }
    }

    /// Whether the factory should build this source.
    pub fn enabled(&self) -> bool {
        match self {
            SourceConfig::Rss(c) => c.enabled,
            SourceConfig::Arxiv(c) => c.enabled,
            SourceConfig::GithubAdvisories(c) => c.enabled,
            SourceConfig::JsonApi(c) => c.enabled,
            SourceConfig::TelegramBot(c) => c.enabled,
            SourceConfig::XRecentSearch(c) => c.enabled,
            SourceConfig::Reddit(c) => c.enabled,
            SourceConfig::ReplayJsonl(c) => c.enabled,
            SourceConfig::Bluesky(c) => c.enabled,
            SourceConfig::TelegramUser(c) => c.enabled,
        }
    }

    /// Poll interval in seconds.
    pub fn poll_secs(&self) -> u64 {
        match self {
            SourceConfig::Rss(c) => c.poll_secs,
            SourceConfig::Arxiv(c) => c.poll_secs,
            SourceConfig::GithubAdvisories(c) => c.poll_secs,
            SourceConfig::JsonApi(c) => c.poll_secs,
            SourceConfig::TelegramBot(c) => c.poll_secs,
            SourceConfig::XRecentSearch(c) => c.poll_secs,
            SourceConfig::Reddit(c) => c.poll_secs,
            SourceConfig::ReplayJsonl(c) => c.poll_secs,
            SourceConfig::Bluesky(c) => c.poll_secs,
            SourceConfig::TelegramUser(c) => c.poll_secs,
        }
    }
}

/// Generic RSS / Atom feed.
#[derive(Deserialize, Serialize, Clone, Debug)]
#[serde(deny_unknown_fields)]
pub struct RssConfig {
    pub id: String,
    #[serde(default = "default_news")]
    pub source_kind: SourceKind,
    #[serde(default = "default_poll_60")]
    pub poll_secs: u64,
    #[serde(default = "default_true")]
    pub enabled: bool,
    pub url: String,
    /// ISO 639-1 language of the feed ("tr", "en"), if known.
    #[serde(default)]
    pub lang: Option<String>,
}

/// arXiv Atom API query. Always `SourceKind::Research`.
#[derive(Deserialize, Serialize, Clone, Debug)]
#[serde(deny_unknown_fields)]
pub struct ArxivConfig {
    pub id: String,
    #[serde(default = "default_arxiv_poll")]
    pub poll_secs: u64,
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// arXiv `search_query` expression, e.g. `cat:cs.CR AND (all:ECDSA OR all:Shor)`.
    pub search_query: String,
    #[serde(default = "default_arxiv_max")]
    pub max_results: u32,
    #[serde(default = "default_arxiv_base")]
    pub base_url: String,
}
fn default_arxiv_poll() -> u64 {
    900
}
fn default_arxiv_max() -> u32 {
    25
}
fn default_arxiv_base() -> String {
    "http://export.arxiv.org/api/query".to_string()
}

/// GitHub global security advisories. Always `SourceKind::Research`.
#[derive(Deserialize, Serialize, Clone, Debug)]
#[serde(deny_unknown_fields)]
pub struct GithubAdvisoriesConfig {
    pub id: String,
    #[serde(default = "default_gh_poll")]
    pub poll_secs: u64,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_gh_per_page")]
    pub per_page: u32,
    /// Keep only advisories affecting one of these package ecosystems (e.g. "rust", "npm").
    /// Empty = all. Matched case-insensitively.
    #[serde(default)]
    pub ecosystems: Vec<String>,
    /// Keep only advisories whose summary, description or package names contain one of
    /// these keywords (case-insensitive). Empty = all.
    #[serde(default)]
    pub keywords: Vec<String>,
    /// Name of the env var holding a GitHub token (optional; raises the rate limit).
    #[serde(default)]
    pub token_env: Option<String>,
    #[serde(default = "default_gh_base")]
    pub base_url: String,
}
fn default_gh_poll() -> u64 {
    600
}
fn default_gh_per_page() -> u32 {
    30
}
fn default_gh_base() -> String {
    "https://api.github.com/advisories".to_string()
}

/// Generic JSON poller with JSON-pointer (RFC 6901) field mapping.
#[derive(Deserialize, Serialize, Clone, Debug)]
#[serde(deny_unknown_fields)]
pub struct JsonApiConfig {
    pub id: String,
    #[serde(default = "default_news")]
    pub source_kind: SourceKind,
    #[serde(default = "default_poll_60")]
    pub poll_secs: u64,
    #[serde(default = "default_true")]
    pub enabled: bool,
    pub url: String,
    /// Extra non-secret request headers.
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    /// Env var holding an API token, sent as `<auth_header>: <auth_prefix><token>`.
    #[serde(default)]
    pub token_env: Option<String>,
    #[serde(default = "default_authorization")]
    pub auth_header: String,
    #[serde(default = "default_bearer")]
    pub auth_prefix: String,
    /// Pointer to the array of items; "" (default) means the document root is the array.
    #[serde(default)]
    pub items_pointer: String,
    /// Pointer (relative to an item) to a stable id. Falls back to the url, then a content hash.
    #[serde(default)]
    pub id_pointer: Option<String>,
    pub title_pointer: String,
    #[serde(default)]
    pub body_pointer: Option<String>,
    #[serde(default)]
    pub time_pointer: Option<String>,
    #[serde(default)]
    pub url_pointer: Option<String>,
    #[serde(default)]
    pub author_pointer: Option<String>,
    #[serde(default)]
    pub time_format: TimeFormat,
    #[serde(default)]
    pub lang: Option<String>,
}

/// Telegram Bot API `getUpdates`.
#[derive(Deserialize, Serialize, Clone, Debug)]
#[serde(deny_unknown_fields)]
pub struct TelegramBotConfig {
    pub id: String,
    #[serde(default = "default_social")]
    pub source_kind: SourceKind,
    #[serde(default = "default_tg_poll")]
    pub poll_secs: u64,
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Env var holding the bot token (required).
    pub token_env: String,
    #[serde(default = "default_tg_base")]
    pub base_url: String,
    /// If non-empty, only chats whose `@username` (without @) or numeric id is listed are kept.
    #[serde(default)]
    pub chat_allowlist: Vec<String>,
    #[serde(default)]
    pub lang: Option<String>,
}
fn default_tg_poll() -> u64 {
    15
}
fn default_tg_base() -> String {
    "https://api.telegram.org".to_string()
}

/// X API v2 recent search.
#[derive(Deserialize, Serialize, Clone, Debug)]
#[serde(deny_unknown_fields)]
pub struct XRecentSearchConfig {
    pub id: String,
    #[serde(default = "default_social")]
    pub source_kind: SourceKind,
    #[serde(default = "default_poll_60")]
    pub poll_secs: u64,
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// X search query, e.g. `(TCMB OR "faiz kararı") lang:tr -is:retweet`.
    pub query: String,
    /// Env var holding the app bearer token (required).
    pub token_env: String,
    /// Clamped to the API's 10..=100 range.
    #[serde(default = "default_x_max")]
    pub max_results: u32,
    #[serde(default = "default_x_base")]
    pub base_url: String,
}
fn default_x_max() -> u32 {
    20
}
fn default_x_base() -> String {
    "https://api.x.com/2/tweets/search/recent".to_string()
}

/// Bluesky accounts through the public AppView API (no account or key needed).
/// Each account is its own source id: `<id>:<handle>`.
#[derive(Deserialize, Serialize, Clone, Debug)]
#[serde(deny_unknown_fields)]
pub struct BlueskyConfig {
    pub id: String,
    #[serde(default = "default_social")]
    pub source_kind: SourceKind,
    #[serde(default = "default_poll_180")]
    pub poll_secs: u64,
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Handles, e.g. `"someone.bsky.social"` (no `@`).
    pub accounts: Vec<String>,
    /// Posts fetched per account per poll (1..=100).
    #[serde(default = "default_bsky_limit")]
    pub limit: u32,
    /// Include reposts of other people's posts (attributed to the original author).
    #[serde(default)]
    pub include_reposts: bool,
    #[serde(default = "default_bsky_base")]
    pub base_url: String,
}
fn default_poll_180() -> u64 {
    180
}
fn default_bsky_limit() -> u32 {
    25
}
fn default_bsky_base() -> String {
    "https://public.api.bsky.app".to_string()
}

/// Public Telegram channels read through Telegram's official user API, logged in once with
/// your own account (`autotrader telegram-login`). Each channel is its own source id:
/// `<id>:<channel>`.
#[derive(Deserialize, Serialize, Clone, Debug)]
#[serde(deny_unknown_fields)]
pub struct TelegramUserConfig {
    pub id: String,
    #[serde(default = "default_social")]
    pub source_kind: SourceKind,
    #[serde(default = "default_poll_180")]
    pub poll_secs: u64,
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Public channel usernames (the part after `t.me/`), without `@`.
    pub channels: Vec<String>,
    /// Messages read per channel per poll (1..=100).
    #[serde(default = "default_tg_limit")]
    pub limit: u32,
    /// Env vars holding the API id and hash from my.telegram.org.
    #[serde(default = "default_tg_id_env")]
    pub api_id_env: String,
    #[serde(default = "default_tg_hash_env")]
    pub api_hash_env: String,
    /// Login session written by `autotrader telegram-login`. Anyone holding this file can use
    /// the Telegram account: keep it private.
    pub session_file: PathBuf,
}
fn default_tg_limit() -> u32 {
    20
}
fn default_tg_id_env() -> String {
    "TG_API_ID".to_string()
}
fn default_tg_hash_env() -> String {
    "TG_API_HASH".to_string()
}

/// Reddit `new.json` listings.
#[derive(Deserialize, Serialize, Clone, Debug)]
#[serde(deny_unknown_fields)]
pub struct RedditConfig {
    pub id: String,
    #[serde(default = "default_social")]
    pub source_kind: SourceKind,
    #[serde(default = "default_poll_60")]
    pub poll_secs: u64,
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Subreddit names without `r/`. Polled in one request (`r/a+b`).
    pub subreddits: Vec<String>,
    #[serde(default = "default_reddit_limit")]
    pub limit: u32,
    /// Overrides `ingest.user_agent`. Reddit asks for a unique, descriptive agent.
    #[serde(default)]
    pub user_agent: Option<String>,
    #[serde(default = "default_reddit_base")]
    pub base_url: String,
}
fn default_reddit_limit() -> u32 {
    25
}
fn default_reddit_base() -> String {
    "https://www.reddit.com".to_string()
}

/// Replays a JSONL file of recorded items against the injected clock.
#[derive(Deserialize, Serialize, Clone, Debug)]
#[serde(deny_unknown_fields)]
pub struct ReplayJsonlConfig {
    pub id: String,
    #[serde(default = "default_replay_poll")]
    pub poll_secs: u64,
    #[serde(default = "default_true")]
    pub enabled: bool,
    pub path: String,
}
fn default_replay_poll() -> u64 {
    1
}

/// One `[[ingest.feeds]]` entry, selected by its `type` key.
#[allow(clippy::large_enum_variant)]
#[derive(Deserialize, Serialize, Clone, Debug)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum FeedConfig {
    ReplayCsv(ReplayCsvConfig),
    Simulated(SimulatedConfig),
    JsonTicker(JsonTickerConfig),
}

impl FeedConfig {
    /// The configured feed id.
    pub fn id(&self) -> &str {
        match self {
            FeedConfig::ReplayCsv(c) => &c.id,
            FeedConfig::Simulated(c) => &c.id,
            FeedConfig::JsonTicker(c) => &c.id,
        }
    }

    /// Whether the factory should build this feed.
    pub fn enabled(&self) -> bool {
        match self {
            FeedConfig::ReplayCsv(c) => c.enabled,
            FeedConfig::Simulated(c) => c.enabled,
            FeedConfig::JsonTicker(c) => c.enabled,
        }
    }

    /// Poll interval in seconds.
    pub fn poll_secs(&self) -> u64 {
        match self {
            FeedConfig::ReplayCsv(c) => c.poll_secs,
            FeedConfig::Simulated(c) => c.poll_secs,
            FeedConfig::JsonTicker(c) => c.poll_secs,
        }
    }
}

/// How `replay_csv` timestamps the quotes it writes.
#[derive(Deserialize, Serialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum QuoteTime {
    /// Quote time = clock time of the poll, and every symbol with a known price is
    /// re-stamped on each poll. Keeps replays from tripping quote-staleness checks between
    /// sparse bars.
    #[default]
    Poll,
    /// Quote time = the moment the information became public: the bar's end for a close,
    /// the bar's start for the open of a bar in progress. Only symbols whose quote changed
    /// since the last poll are written.
    BarEnd,
}

/// CSV bar replay.
#[derive(Deserialize, Serialize, Clone, Debug)]
#[serde(deny_unknown_fields)]
pub struct ReplayCsvConfig {
    pub id: String,
    #[serde(default = "default_replay_poll")]
    pub poll_secs: u64,
    #[serde(default = "default_true")]
    pub enabled: bool,
    pub path: String,
    #[serde(default = "default_spread")]
    pub half_spread_bps: f64,
    #[serde(default)]
    pub quote_time: QuoteTime,
    /// Bar duration in seconds. `None` = infer per symbol as the minimum positive gap
    /// between consecutive bars (a symbol with a single bar uses 3600 and logs a warning).
    /// A bar is released only once `start + duration <= now`.
    #[serde(default)]
    pub bar_secs: Option<u64>,
}
fn default_spread() -> f64 {
    5.0
}

/// One simulated instrument.
#[derive(Deserialize, Serialize, Clone, Debug)]
#[serde(deny_unknown_fields)]
pub struct SimSymbol {
    pub symbol: String,
    pub start_price: f64,
    /// Annualised drift (0.10 = +10 %/year).
    #[serde(default)]
    pub drift: f64,
    /// Annualised volatility (0.30 = 30 %).
    #[serde(default = "default_vol")]
    pub vol: f64,
}
fn default_vol() -> f64 {
    0.20
}

/// Seeded geometric random walk.
#[derive(Deserialize, Serialize, Clone, Debug)]
#[serde(deny_unknown_fields)]
pub struct SimulatedConfig {
    pub id: String,
    #[serde(default = "default_poll_60")]
    pub poll_secs: u64,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_seed")]
    pub seed: u64,
    /// Bar length in seconds; defaults to `poll_secs`.
    #[serde(default)]
    pub bar_secs: Option<u64>,
    /// Bars generated ahead of the first poll so volatility lookbacks have data.
    #[serde(default = "default_history")]
    pub history_bars: u32,
    #[serde(default = "default_spread")]
    pub half_spread_bps: f64,
    pub symbols: Vec<SimSymbol>,
}
fn default_seed() -> u64 {
    42
}
fn default_history() -> u32 {
    60
}

/// One instrument polled by `json_ticker`.
#[derive(Deserialize, Serialize, Clone, Debug)]
#[serde(deny_unknown_fields)]
pub struct TickerSymbol {
    /// Universe symbol the quote is written under (e.g. "BTCTRY").
    pub symbol: String,
    pub url: String,
    /// Pointer to the last price (number or numeric string).
    pub price_pointer: String,
    #[serde(default)]
    pub bid_pointer: Option<String>,
    #[serde(default)]
    pub ask_pointer: Option<String>,
    #[serde(default)]
    pub volume_pointer: Option<String>,
    /// Pointer to the exchange timestamp. Without it the poll time is used.
    #[serde(default)]
    pub time_pointer: Option<String>,
    #[serde(default)]
    pub time_format: TimeFormat,
    /// Multiply every price by this (unit conversion), e.g. 1/31.1034768 to turn a per-troy-ounce
    /// gold token price into a per-gram price. Default 1.
    #[serde(default = "default_scale")]
    pub scale: f64,
}

fn default_scale() -> f64 {
    1.0
}

/// Generic HTTP ticker poller.
#[derive(Deserialize, Serialize, Clone, Debug)]
#[serde(deny_unknown_fields)]
pub struct JsonTickerConfig {
    pub id: String,
    #[serde(default = "default_ticker_poll")]
    pub poll_secs: u64,
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Bucket length for the bars built from polls; defaults to `poll_secs`.
    #[serde(default)]
    pub bar_secs: Option<u64>,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    #[serde(default)]
    pub token_env: Option<String>,
    #[serde(default = "default_authorization")]
    pub auth_header: String,
    #[serde(default = "default_bearer")]
    pub auth_prefix: String,
    /// Extra request headers whose values are secrets read from environment variables:
    /// header name -> variable name, e.g. `{ "APCA-API-KEY-ID" = "ALPACA_KEY_ID" }`. Every listed
    /// variable must be set; the values are redacted from logs and errors.
    #[serde(default)]
    pub header_envs: BTreeMap<String, String>,
    /// When a secret variable (`token_env` / `header_envs`) is not set, skip this feed with a
    /// warning instead of refusing to start. For optional feeds that need an account.
    #[serde(default)]
    pub skip_without_secrets: bool,
    pub symbols: Vec<TickerSymbol>,
}
fn default_ticker_poll() -> u64 {
    5
}
