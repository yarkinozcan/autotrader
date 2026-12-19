//! Public Telegram channels through Telegram's official user API (MTProto, via `grammers`).
//!
//! Unlike the bot source, this reads any public channel by its name, using a one-time login with
//! your own account (`autotrader telegram-login`). The login is kept in `session_file`; whoever
//! holds that file can use the account, so it must stay private. Reading is gentle: each channel
//! is asked once per poll for its latest messages, and names are resolved once per run.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Context;
use async_trait::async_trait;
use at_core::{RawItem, Source, Timestamp};
use grammers_client::{Client, SignInError};
use grammers_mtsender::SenderPool;
use grammers_session::storages::MemorySession;
use grammers_session::types::{DcOption, PeerRef};
use grammers_session::{Session, SessionData};
use serde::{Deserialize, Serialize};
use tokio::sync::OnceCell;

use super::common::{meta, Candidate, SourceCore};
use crate::config::TelegramUserConfig;
use crate::runtime::IngestRuntime;

/// One channel message.
#[derive(Debug, Clone, PartialEq)]
pub struct TgMessage {
    pub id: i32,
    pub text: String,
    pub date: Timestamp,
}

/// Reads public channels. The real implementation talks to Telegram; tests use a fake.
#[async_trait]
pub trait ChannelReader: Send + Sync {
    /// The newest `limit` messages of a public channel (any order).
    async fn recent(&self, channel: &str, limit: usize) -> anyhow::Result<Vec<TgMessage>>;
}

/// `t.me/<name>`: 5-32 letters, digits or underscores.
pub fn valid_channel(name: &str) -> bool {
    (5..=32).contains(&name.len()) && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

pub struct TelegramUserSource {
    core: SourceCore,
    channels: Vec<String>,
    limit: usize,
    reader: Arc<dyn ChannelReader>,
    /// Highest message id handed on, per channel (this run).
    last_id: Mutex<HashMap<String, i32>>,
}

impl TelegramUserSource {
    pub fn new(
        cfg: &TelegramUserConfig,
        reader: Arc<dyn ChannelReader>,
        rt: &IngestRuntime,
    ) -> anyhow::Result<Self> {
        anyhow::ensure!(
            !cfg.channels.is_empty(),
            "telegram_user '{}': channels is empty",
            cfg.id
        );
        let mut channels = Vec::new();
        for c in &cfg.channels {
            let name = c
                .trim()
                .trim_start_matches('@')
                .trim_start_matches("https://t.me/")
                .to_string();
            anyhow::ensure!(
                valid_channel(&name),
                "telegram_user '{}': invalid channel name {c:?}",
                cfg.id
            );
            channels.push(name);
        }
        anyhow::ensure!(
            (1..=100).contains(&cfg.limit),
            "telegram_user '{}': limit must be in 1..=100",
            cfg.id
        );
        Ok(TelegramUserSource {
            core: SourceCore::new(&cfg.id, cfg.source_kind, cfg.poll_secs, rt),
            channels,
            limit: cfg.limit as usize,
            reader,
            last_id: Mutex::new(HashMap::new()),
        })
    }
}

#[async_trait]
impl Source for TelegramUserSource {
    fn id(&self) -> &str {
        &self.core.id
    }

    fn poll_interval(&self) -> Duration {
        self.core.interval
    }

    /// A failing channel is logged and skipped; the poll fails only if every channel failed.
    async fn poll(&self) -> anyhow::Result<Vec<RawItem>> {
        let mut cands = Vec::new();
        let mut first_err = None;
        let mut failures = 0;
        for channel in &self.channels {
            match self.reader.recent(channel, self.limit).await {
                Ok(mut msgs) => {
                    msgs.sort_by_key(|m| m.id);
                    let last = self
                        .last_id
                        .lock()
                        .map(|m| m.get(channel).copied().unwrap_or(0))
                        .unwrap_or(0);
                    let mut newest = last;
                    for m in msgs.into_iter().filter(|m| m.id > last) {
                        newest = newest.max(m.id);
                        if m.text.trim().is_empty() {
                            continue; // photo or video without a caption
                        }
                        cands.push(Candidate {
                            key: format!("{channel}/{}", m.id),
                            title: String::new(), // the first line of the text becomes the title
                            body: m.text,
                            url: Some(format!("https://t.me/{channel}/{}", m.id)),
                            published_at: Some(m.date),
                            author: None,
                            lang: None,
                            channel: Some(channel.clone()),
                            metadata: meta("telegram_user"),
                        });
                    }
                    if let Ok(mut map) = self.last_id.lock() {
                        map.insert(channel.clone(), newest);
                    }
                }
                Err(e) => {
                    tracing::warn!(source = %self.core.id, channel = %channel, error = %format!("{e:#}"), "telegram channel failed");
                    failures += 1;
                    first_err.get_or_insert(e);
                }
            }
        }
        if failures == self.channels.len() {
            if let Some(e) = first_err {
                return Err(e.context(format!("{}: every channel failed", self.core.id)));
            }
        }
        Ok(self.core.finish(cands))
    }
}

// ----------------------------------------------------------------------------- session file

/// What is kept of a login: the home data centre and its keys.
#[derive(Serialize, Deserialize)]
struct SavedSession {
    home_dc: i32,
    dc_options: Vec<DcOption>,
}

fn load_session(path: &Path) -> anyhow::Result<MemorySession> {
    let mut data = SessionData::default();
    if path.exists() {
        let text =
            std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        let saved: SavedSession =
            serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
        data.home_dc = saved.home_dc;
        for d in saved.dc_options {
            data.dc_options.insert(d.id, d);
        }
    }
    Ok(MemorySession::from(data))
}

fn save_session(session: &MemorySession, path: &Path) -> anyhow::Result<()> {
    let home_dc = session.home_dc_id().map_err(|e| anyhow::anyhow!("{e}"))?;
    let dc_options = (1..=5)
        .filter_map(|id| session.dc_option(id).ok().flatten())
        .collect();
    let text = serde_json::to_string(&SavedSession {
        home_dc,
        dc_options,
    })?;
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, text).with_context(|| format!("writing {}", tmp.display()))?;
    std::fs::rename(&tmp, path).with_context(|| format!("replacing {}", path.display()))?;
    Ok(())
}

async fn connect(api_id: i32, session_file: &Path) -> anyhow::Result<(Client, Arc<MemorySession>)> {
    let session = Arc::new(load_session(session_file)?);
    let SenderPool { runner, handle, .. } = SenderPool::new(Arc::clone(&session), api_id);
    let client = Client::new(handle);
    tokio::spawn(runner.run());
    Ok((client, session))
}

// ----------------------------------------------------------------------------- real reader

/// Reads channels with the logged-in account in `session_file`.
pub struct GrammersReader {
    api_id: i32,
    session_file: PathBuf,
    client: OnceCell<(Client, Arc<MemorySession>)>,
    peers: tokio::sync::Mutex<HashMap<String, PeerRef>>,
}

impl GrammersReader {
    pub fn new(api_id: i32, session_file: PathBuf) -> Self {
        GrammersReader {
            api_id,
            session_file,
            client: OnceCell::new(),
            peers: tokio::sync::Mutex::new(HashMap::new()),
        }
    }

    async fn client(&self) -> anyhow::Result<&Client> {
        let (client, session) = self
            .client
            .get_or_try_init(|| async {
                let (client, session) = connect(self.api_id, &self.session_file).await?;
                anyhow::ensure!(
                    client.is_authorized().await?,
                    "Telegram is not logged in: run telegram-login.bat once"
                );
                Ok::<_, anyhow::Error>((client, session))
            })
            .await?;
        // Keep the file current (keys for other data centres are added as they are used).
        let _ = save_session(session, &self.session_file);
        Ok(client)
    }
}

#[async_trait]
impl ChannelReader for GrammersReader {
    async fn recent(&self, channel: &str, limit: usize) -> anyhow::Result<Vec<TgMessage>> {
        let client = self.client().await?;
        let peer = {
            let mut peers = self.peers.lock().await;
            match peers.get(channel) {
                Some(p) => *p,
                None => {
                    let found = client
                        .resolve_username(channel)
                        .await?
                        .ok_or_else(|| anyhow::anyhow!("no public channel named {channel}"))?;
                    let r = found
                        .to_ref()
                        .await
                        .map_err(|e| anyhow::anyhow!("{channel}: {e}"))?
                        .ok_or_else(|| anyhow::anyhow!("{channel}: cannot be read"))?;
                    peers.insert(channel.to_string(), r);
                    r
                }
            }
        };
        let mut it = client.iter_messages(peer).limit(limit);
        let mut out = Vec::new();
        while let Some(m) = it.next().await? {
            let date =
                chrono::DateTime::from_timestamp(m.date().as_second(), 0).unwrap_or_default();
            out.push(TgMessage {
                id: m.id(),
                text: m.text().to_string(),
                date,
            });
        }
        Ok(out)
    }
}

// ----------------------------------------------------------------------------- login / logout

/// Questions the login asks; `secret` answers (2FA password) must not be echoed.
pub trait LoginPrompt {
    fn ask(&self, question: &str, secret: bool) -> anyhow::Result<String>;
}

/// One-time interactive login with your own Telegram account. Telegram sends a code to your
/// Telegram app; you type it here. Saves the session to `session_file`. Returns the account name.
pub async fn telegram_login(
    api_id: i32,
    api_hash: &str,
    session_file: &Path,
    prompt: &dyn LoginPrompt,
) -> anyhow::Result<String> {
    let (client, session) = connect(api_id, session_file).await?;
    if client.is_authorized().await? {
        save_session(&session, session_file)?;
        return Ok("(already logged in)".to_string());
    }
    let phone = prompt.ask(
        "Phone number in international format (e.g. +905xxxxxxxxx): ",
        false,
    )?;
    let token = client
        .request_login_code(phone.trim(), api_hash)
        .await
        .context("asking Telegram for a login code")?;
    let code = prompt.ask("Code Telegram sent to your Telegram app: ", false)?;
    let user = match client.sign_in(&token, code.trim()).await {
        Ok(u) => u,
        Err(SignInError::PasswordRequired(pt)) => {
            let hint = pt.hint().unwrap_or("none").to_string();
            let pw = prompt.ask(
                &format!("Two-step verification password (hint: {hint}): "),
                true,
            )?;
            client
                .check_password(pt, pw.trim())
                .await
                .context("checking the password")?
        }
        Err(e) => return Err(anyhow::anyhow!("signing in: {e}")),
    };
    save_session(&session, session_file)?;
    Ok(user.full_name())
}

/// Ends the session on Telegram's side (it disappears from Settings > Devices) and deletes the
/// session file.
pub async fn telegram_logout(api_id: i32, session_file: &Path) -> anyhow::Result<()> {
    if session_file.exists() {
        let (client, _) = connect(api_id, session_file).await?;
        if client.is_authorized().await.unwrap_or(false) {
            client.sign_out().await.context("signing out")?;
        }
        std::fs::remove_file(session_file)
            .with_context(|| format!("deleting {}", session_file.display()))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn channel_names() {
        assert!(valid_channel("bloomberght"));
        assert!(valid_channel("some_channel1"));
        assert!(!valid_channel("abc"));
        assert!(!valid_channel("bad-name"));
        assert!(!valid_channel("x/../y"));
    }

    #[test]
    fn session_file_round_trip_keeps_the_keys() {
        let dir = tempfile_dir();
        let path = dir.join("tg.session.json");
        let s = load_session(&path).unwrap(); // no file: a fresh session
        save_session(&s, &path).unwrap();
        let again = load_session(&path).unwrap();
        assert_eq!(s.home_dc_id().unwrap(), again.home_dc_id().unwrap());
        for id in 1..=5 {
            assert_eq!(s.dc_option(id).unwrap(), again.dc_option(id).unwrap());
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    fn tempfile_dir() -> PathBuf {
        let d = std::env::temp_dir().join(format!("tgsess-{}", at_core::new_id()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }
}
