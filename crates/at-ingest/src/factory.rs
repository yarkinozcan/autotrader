//! Builds sources and feeds from config. Disabled entries are skipped entirely (their
//! env vars and files are not touched); an enabled entry with a missing secret or file
//! fails the build with an error naming the entry and the variable.

use std::sync::Arc;

use anyhow::Context;
use at_core::{Clock, HttpClient, MarketFeed, Source};

use crate::config::{FeedConfig, IngestConfig, SourceConfig};
use crate::feeds::{JsonTickerFeed, ReplayCsvFeed, SimulatedFeed};
use crate::runtime::IngestRuntime;
use crate::sources::{
    ArxivSource, GithubAdvisoriesSource, JsonApiSource, RedditSource, ReplayJsonlSource, RssSource,
    TelegramBotSource, XRecentSearchSource,
};

/// Environment lookup. Injected so tests never touch the process environment.
pub type EnvLookup<'a> = &'a dyn Fn(&str) -> Option<String>;

/// Reads a variable from the process environment (the default [`EnvLookup`]).
pub fn process_env(name: &str) -> Option<String> {
    std::env::var(name).ok()
}

fn require_env(env: EnvLookup<'_>, var: &str, what: &str) -> anyhow::Result<String> {
    match env(var).map(|v| v.trim().to_string()) {
        Some(v) if !v.is_empty() => Ok(v),
        _ => anyhow::bail!("{what}: required environment variable {var} is not set (or empty)"),
    }
}

fn optional_env(
    env: EnvLookup<'_>,
    var: &Option<String>,
    what: &str,
) -> anyhow::Result<Option<String>> {
    var.as_deref()
        .map(|v| require_env(env, v, what))
        .transpose()
}

/// Build every enabled source, reading secrets from the process environment.
pub fn build_sources(
    cfg: &IngestConfig,
    http: Arc<dyn HttpClient>,
    clock: Arc<dyn Clock>,
) -> anyhow::Result<Vec<Arc<dyn Source>>> {
    build_sources_with_env(cfg, http, clock, &process_env)
}

/// [`build_sources`] with an explicit environment lookup.
pub fn build_sources_with_env(
    cfg: &IngestConfig,
    http: Arc<dyn HttpClient>,
    clock: Arc<dyn Clock>,
    env: EnvLookup<'_>,
) -> anyhow::Result<Vec<Arc<dyn Source>>> {
    build_sources_seeded(cfg, http, clock, env, Default::default())
}

/// [`build_sources_with_env`] where each source starts with `seen` keys (by source id) already
/// marked as seen: used after a restart so items still in the feeds are not handled twice.
pub fn build_sources_seeded(
    cfg: &IngestConfig,
    http: Arc<dyn HttpClient>,
    clock: Arc<dyn Clock>,
    env: EnvLookup<'_>,
    seen: std::collections::BTreeMap<String, Vec<String>>,
) -> anyhow::Result<Vec<Arc<dyn Source>>> {
    cfg.validate()?;
    let rt = IngestRuntime::new(http, clock, cfg).with_seen_seed(seen);
    let mut out: Vec<Arc<dyn Source>> = Vec::new();
    for sc in cfg.sources.iter().filter(|s| s.enabled()) {
        let what = format!("source '{}'", sc.id());
        let src: Arc<dyn Source> = match sc {
            SourceConfig::Rss(c) => Arc::new(RssSource::new(c, &rt)?),
            SourceConfig::Arxiv(c) => Arc::new(ArxivSource::new(c, &rt)?),
            SourceConfig::GithubAdvisories(c) => {
                let token = optional_env(env, &c.token_env, &what)?;
                Arc::new(GithubAdvisoriesSource::new(c, token, &rt)?)
            }
            SourceConfig::JsonApi(c) => {
                let token = optional_env(env, &c.token_env, &what)?;
                Arc::new(JsonApiSource::new(c, token, &rt)?)
            }
            SourceConfig::TelegramBot(c) => {
                let token = require_env(env, &c.token_env, &what)?;
                Arc::new(TelegramBotSource::new(c, token, &rt)?)
            }
            SourceConfig::XRecentSearch(c) => {
                let token = require_env(env, &c.token_env, &what)?;
                Arc::new(XRecentSearchSource::new(c, token, &rt)?)
            }
            SourceConfig::Reddit(c) => Arc::new(RedditSource::new(c, &rt)?),
            SourceConfig::Bluesky(c) => Arc::new(crate::sources::BlueskySource::new(c, &rt)?),
            SourceConfig::TelegramUser(c) => {
                // Optional until set up: without the API keys or a login it is skipped.
                let api_id = env(&c.api_id_env).and_then(|v| v.trim().parse::<i32>().ok());
                let has_hash = env(&c.api_hash_env).is_some_and(|v| !v.trim().is_empty());
                match api_id {
                    Some(api_id) if has_hash && c.session_file.exists() => {
                        let reader = Arc::new(crate::sources::GrammersReader::new(
                            api_id,
                            c.session_file.clone(),
                        ));
                        Arc::new(crate::sources::TelegramUserSource::new(c, reader, &rt)?)
                    }
                    _ => {
                        tracing::warn!(
                            source = %c.id,
                            "skipping Telegram channels: set {} and {} and run telegram-login.bat once",
                            c.api_id_env,
                            c.api_hash_env
                        );
                        continue;
                    }
                }
            }
            SourceConfig::ReplayJsonl(c) => Arc::new(ReplayJsonlSource::from_file(
                &c.id,
                c.poll_secs,
                &c.path,
                &rt,
            )?),
        };
        out.push(src);
    }
    Ok(out)
}

/// Build every enabled feed, reading secrets from the process environment.
pub fn build_feeds(
    cfg: &IngestConfig,
    http: Arc<dyn HttpClient>,
    clock: Arc<dyn Clock>,
) -> anyhow::Result<Vec<Arc<dyn MarketFeed>>> {
    build_feeds_with_env(cfg, http, clock, &process_env)
}

/// [`build_feeds`] with an explicit environment lookup.
pub fn build_feeds_with_env(
    cfg: &IngestConfig,
    http: Arc<dyn HttpClient>,
    clock: Arc<dyn Clock>,
    env: EnvLookup<'_>,
) -> anyhow::Result<Vec<Arc<dyn MarketFeed>>> {
    cfg.validate()?;
    let rt = IngestRuntime::new(http, clock, cfg);
    let mut out: Vec<Arc<dyn MarketFeed>> = Vec::new();
    for fc in cfg.feeds.iter().filter(|f| f.enabled()) {
        let what = format!("feed '{}'", fc.id());
        let feed: Arc<dyn MarketFeed> = match fc {
            FeedConfig::ReplayCsv(c) => Arc::new(ReplayCsvFeed::from_config(c, &rt).context(what)?),
            FeedConfig::Simulated(c) => Arc::new(SimulatedFeed::new(c, &rt)?),
            FeedConfig::JsonTicker(c) => {
                let secrets = (|| -> anyhow::Result<_> {
                    let token = optional_env(env, &c.token_env, &what)?;
                    let mut secret_headers = Vec::new();
                    for (header, var) in &c.header_envs {
                        secret_headers.push((header.clone(), require_env(env, var, &what)?));
                    }
                    Ok((token, secret_headers))
                })();
                let (token, secret_headers) = match secrets {
                    Ok(s) => s,
                    Err(e) if c.skip_without_secrets => {
                        tracing::warn!(feed = %c.id, error = %format!("{e:#}"), "skipping price feed: its account keys are not set");
                        continue;
                    }
                    Err(e) => return Err(e),
                };
                Arc::new(JsonTickerFeed::with_secret_headers(
                    c,
                    token,
                    secret_headers,
                    &rt,
                )?)
            }
        };
        out.push(feed);
    }
    Ok(out)
}
