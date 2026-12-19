//! Platform configuration (`[platform]` section of the application config).

use std::path::PathBuf;

use anyhow::Context;
use serde::{Deserialize, Serialize};

use at_core::Severity;

/// Operations-layer settings. Secrets are never stored here: every `*_env` field names an
/// environment variable that is read at start-up.
#[derive(Deserialize, Serialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct PlatformConfig {
    /// Directory for the journal database and the `KILL` file.
    pub data_dir: PathBuf,
    /// Journal database path. `None` means `<data_dir>/journal.sqlite`.
    pub journal_path: Option<PathBuf>,
    /// Pace of the live loop's housekeeping tick (executor tick, snapshot, kill-switch check).
    pub tick_interval_secs: u64,
    /// How often the live loop reconciles the ledger against the broker.
    pub reconcile_secs: u64,
    /// Minimum spacing between journaled portfolio snapshots.
    pub snapshot_secs: u64,
    /// Ops HTTP API bind address. Loopback by default.
    pub ops_bind: String,
    /// Folder holding the dashboard page (`index.html`), relative to the working directory.
    /// The page is read from disk on every load, so it can be updated without restarting the
    /// engine; a built-in copy is used if the file is missing.
    pub dashboard_dir: std::path::PathBuf,
    /// Name of an env var holding a bearer token for the ops API (required for non-loopback binds).
    pub ops_token_env: Option<String>,
    /// Capacity of the channel between source tasks and the processing task.
    pub channel_capacity: usize,
    /// Per-call timeout for verifier / reasoner / executor calls.
    pub stage_timeout_secs: u64,
    /// Consecutive task failures before the supervisor raises an alert.
    pub alert_after_failures: u32,
    /// Supervisor restart backoff, first delay.
    pub backoff_initial_secs: u64,
    /// Supervisor restart backoff cap.
    pub backoff_max_secs: u64,
    /// Identical alerts (same rate-limit key) are suppressed for this long.
    pub alert_rate_limit_secs: u64,
    /// Per-notifier delivery timeout.
    pub notify_timeout_secs: u64,
    /// Notification channels.
    pub notifiers: NotifierConfig,
    /// Learning which sources turn out right (`[platform.outcomes]`).
    pub outcomes: crate::outcomes::OutcomesConfig,
}

impl Default for PlatformConfig {
    fn default() -> Self {
        PlatformConfig {
            data_dir: PathBuf::from("data"),
            journal_path: None,
            tick_interval_secs: 5,
            reconcile_secs: 300,
            snapshot_secs: 60,
            ops_bind: "127.0.0.1:9184".into(),
            dashboard_dir: "dashboard".into(),
            ops_token_env: None,
            channel_capacity: 1024,
            stage_timeout_secs: 120,
            alert_after_failures: 5,
            backoff_initial_secs: 1,
            backoff_max_secs: 300,
            alert_rate_limit_secs: 300,
            notify_timeout_secs: 10,
            notifiers: NotifierConfig::default(),
            outcomes: crate::outcomes::OutcomesConfig::default(),
        }
    }
}

impl PlatformConfig {
    /// Parse a full application config document and read its `[platform]` table
    /// (an absent table yields the defaults).
    pub fn from_toml_str(s: &str) -> anyhow::Result<Self> {
        #[derive(Deserialize, Default)]
        struct Doc {
            #[serde(default)]
            platform: PlatformConfig,
        }
        let doc: Doc = toml::from_str(s).context("parsing [platform] config")?;
        doc.platform.validate()?;
        Ok(doc.platform)
    }

    /// Effective journal database path.
    pub fn journal_file(&self) -> PathBuf {
        self.journal_path
            .clone()
            .unwrap_or_else(|| self.data_dir.join("journal.sqlite"))
    }

    /// Reject settings that would make the loops spin or never fire.
    pub fn validate(&self) -> anyhow::Result<()> {
        let positive = [
            ("tick_interval_secs", self.tick_interval_secs),
            ("reconcile_secs", self.reconcile_secs),
            ("snapshot_secs", self.snapshot_secs),
            ("stage_timeout_secs", self.stage_timeout_secs),
            ("backoff_initial_secs", self.backoff_initial_secs),
            ("backoff_max_secs", self.backoff_max_secs),
            ("notify_timeout_secs", self.notify_timeout_secs),
        ];
        for (name, v) in positive {
            anyhow::ensure!(v > 0, "platform.{name} must be > 0");
        }
        self.outcomes.validate()?;
        anyhow::ensure!(
            self.channel_capacity > 0,
            "platform.channel_capacity must be > 0"
        );
        anyhow::ensure!(
            self.alert_after_failures > 0,
            "platform.alert_after_failures must be > 0"
        );
        anyhow::ensure!(
            self.backoff_max_secs >= self.backoff_initial_secs,
            "platform.backoff_max_secs must be >= backoff_initial_secs"
        );
        Ok(())
    }
}

/// All notification channels.
#[derive(Deserialize, Serialize, Clone, Debug, PartialEq, Default)]
#[serde(default)]
pub struct NotifierConfig {
    /// Structured log output.
    pub log: LogNotifierConfig,
    /// Telegram bot messages.
    pub telegram: TelegramConfig,
    /// Generic JSON webhook.
    pub webhook: WebhookConfig,
}

/// Log notifier settings.
#[derive(Deserialize, Serialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct LogNotifierConfig {
    /// Whether the log notifier is created.
    pub enabled: bool,
    /// Lowest severity forwarded.
    pub min_severity: Severity,
}

impl Default for LogNotifierConfig {
    fn default() -> Self {
        LogNotifierConfig {
            enabled: true,
            min_severity: Severity::Info,
        }
    }
}

/// Telegram notifier settings. Disabled by default.
#[derive(Deserialize, Serialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct TelegramConfig {
    /// Whether the notifier is created (missing env vars are then a start-up error).
    pub enabled: bool,
    /// Lowest severity forwarded.
    pub min_severity: Severity,
    /// Env var holding the bot token.
    pub token_env: String,
    /// Env var holding the destination chat id.
    pub chat_id_env: String,
}

impl Default for TelegramConfig {
    fn default() -> Self {
        TelegramConfig {
            enabled: false,
            min_severity: Severity::Warning,
            token_env: "TELEGRAM_BOT_TOKEN".into(),
            chat_id_env: "TELEGRAM_CHAT_ID".into(),
        }
    }
}

/// Webhook notifier settings. Disabled by default.
#[derive(Deserialize, Serialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct WebhookConfig {
    /// Whether the notifier is created.
    pub enabled: bool,
    /// Lowest severity forwarded.
    pub min_severity: Severity,
    /// Env var holding the webhook URL (often itself a secret).
    pub url_env: String,
    /// Optional env var holding a bearer token sent as `Authorization: Bearer ...`.
    pub bearer_token_env: Option<String>,
}

impl Default for WebhookConfig {
    fn default() -> Self {
        WebhookConfig {
            enabled: false,
            min_severity: Severity::Critical,
            url_env: "ALERT_WEBHOOK_URL".into(),
            bearer_token_env: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_safe_and_valid() {
        let c = PlatformConfig::default();
        c.validate().unwrap();
        assert_eq!(c.ops_bind, "127.0.0.1:9184");
        assert_eq!(c.journal_file(), PathBuf::from("data/journal.sqlite"));
        assert!(!c.notifiers.telegram.enabled);
    }

    #[test]
    fn shipped_example_parses() {
        let c =
            PlatformConfig::from_toml_str(include_str!("../../../config/examples/platform.toml"))
                .unwrap();
        assert_eq!(c.tick_interval_secs, 5);
        assert_eq!(c.notifiers.telegram.token_env, "TELEGRAM_BOT_TOKEN");
    }

    #[test]
    fn missing_table_gives_defaults_and_zero_intervals_fail() {
        assert_eq!(
            PlatformConfig::from_toml_str("").unwrap(),
            PlatformConfig::default()
        );
        assert!(PlatformConfig::from_toml_str("[platform]\ntick_interval_secs = 0").is_err());
        assert!(PlatformConfig::from_toml_str(
            "[platform]\nbackoff_initial_secs = 10\nbackoff_max_secs = 1"
        )
        .is_err());
    }
}
