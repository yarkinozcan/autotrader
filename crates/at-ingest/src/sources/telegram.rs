//! Telegram Bot API `getUpdates` source.
//!
//! Limit: a bot only receives posts from channels/groups it has been added to. It cannot
//! read arbitrary public channels. The bot token is part of the Telegram URL scheme, so
//! every error message is scrubbed of it before being returned.

use std::sync::Mutex;
use std::time::Duration;

use async_trait::async_trait;
use at_core::{RawItem, Source};
use serde_json::Value;

use super::common::{meta, Candidate, SourceCore};
use crate::config::TelegramBotConfig;
use crate::runtime::IngestRuntime;
use crate::text::{from_unix_seconds, scalar_string, url_encode};

/// Long-polls (non-blocking, `timeout=0`) the bot's update queue.
pub struct TelegramBotSource {
    core: SourceCore,
    base_url: String,
    token: String,
    allowlist: Vec<String>,
    lang: Option<String>,
    /// Next `offset` to request (= highest seen update_id + 1).
    offset: Mutex<Option<i64>>,
}

impl TelegramBotSource {
    /// `token` is the already-resolved bot token.
    pub fn new(cfg: &TelegramBotConfig, token: String, rt: &IngestRuntime) -> anyhow::Result<Self> {
        anyhow::ensure!(
            !token.trim().is_empty(),
            "telegram_bot '{}': empty token",
            cfg.id
        );
        Ok(TelegramBotSource {
            core: SourceCore::new(&cfg.id, cfg.source_kind, cfg.poll_secs, rt),
            base_url: cfg.base_url.trim_end_matches('/').to_string(),
            token,
            allowlist: cfg
                .chat_allowlist
                .iter()
                .map(|s| s.trim().trim_start_matches('@').to_lowercase())
                .collect(),
            lang: cfg.lang.clone(),
            offset: Mutex::new(None),
        })
    }

    fn allowed(&self, username: Option<&str>, chat_id: &str) -> bool {
        self.allowlist.is_empty()
            || self
                .allowlist
                .iter()
                .any(|a| a == chat_id || username.is_some_and(|u| u.to_lowercase() == *a))
    }
}

#[async_trait]
impl Source for TelegramBotSource {
    fn id(&self) -> &str {
        &self.core.id
    }

    fn poll_interval(&self) -> Duration {
        self.core.interval
    }

    async fn poll(&self) -> anyhow::Result<Vec<RawItem>> {
        let offset = *self.offset.lock().unwrap_or_else(|p| p.into_inner());
        let mut url = format!(
            "{}/bot{}/getUpdates?timeout=0&allowed_updates={}",
            self.base_url,
            self.token,
            url_encode(r#"["message","channel_post"]"#)
        );
        if let Some(o) = offset {
            url.push_str(&format!("&offset={o}"));
        }
        let json = self
            .core
            .fetch_json(&url, &[], &[self.token.as_str()])
            .await?;
        if json.get("ok").and_then(Value::as_bool) != Some(true) {
            let desc = json
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or("no description");
            anyhow::bail!("{}: Telegram API returned ok=false: {desc}", self.core.id);
        }
        let updates = json
            .get("result")
            .and_then(Value::as_array)
            .ok_or_else(|| {
                anyhow::anyhow!("{}: Telegram response has no result array", self.core.id)
            })?;

        let mut max_update: Option<i64> = None;
        let mut cands = Vec::new();
        for u in updates {
            let Some(uid) = u.get("update_id").and_then(Value::as_i64) else {
                tracing::warn!(source = %self.core.id, "update without update_id skipped");
                continue;
            };
            max_update = Some(max_update.map_or(uid, |m| m.max(uid)));
            let Some(msg) = u.get("channel_post").or_else(|| u.get("message")) else {
                continue;
            };
            let text = msg
                .get("text")
                .and_then(Value::as_str)
                .or_else(|| msg.get("caption").and_then(Value::as_str))
                .unwrap_or("");
            if text.trim().is_empty() {
                continue;
            }
            let chat_id = msg
                .pointer("/chat/id")
                .and_then(scalar_string)
                .unwrap_or_default();
            let username = msg.pointer("/chat/username").and_then(Value::as_str);
            if !self.allowed(username, &chat_id) {
                continue;
            }
            let channel = username
                .map(str::to_string)
                .or_else(|| Some(chat_id.clone()).filter(|c| !c.is_empty()));
            let message_id = msg
                .get("message_id")
                .and_then(scalar_string)
                .unwrap_or_else(|| uid.to_string());
            let author = msg
                .get("author_signature")
                .and_then(Value::as_str)
                .or_else(|| msg.pointer("/from/username").and_then(Value::as_str))
                .map(str::to_string);
            let url = username.map(|u| format!("https://t.me/{u}/{message_id}"));
            let mut metadata = meta("telegram_bot");
            if let Some(t) = msg.pointer("/chat/title").and_then(Value::as_str) {
                metadata.insert("chat_title".into(), t.to_string());
            }
            cands.push(Candidate {
                key: format!("{chat_id}:{message_id}"),
                title: String::new(),
                body: text.to_string(),
                url,
                published_at: msg
                    .get("date")
                    .and_then(Value::as_f64)
                    .and_then(from_unix_seconds),
                author,
                lang: self.lang.clone(),
                channel,
                metadata,
            });
        }
        let items = self.core.finish(cands);
        // Advance only after the whole response parsed, so a failure re-reads the batch.
        if let Some(m) = max_update {
            *self.offset.lock().unwrap_or_else(|p| p.into_inner()) = Some(m + 1);
        }
        Ok(items)
    }
}
