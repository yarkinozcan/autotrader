//! Alert delivery: notifier trait and implementations, severity thresholds, and the alert
//! rate limiter used to keep an outage from flooding the journal and the operator's phone.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Context;
use async_trait::async_trait;
use chrono::Duration as ChronoDuration;
use serde_json::json;

use at_core::{Alert, HttpClient, Severity, Timestamp};

use crate::config::NotifierConfig;

/// A channel alerts can be delivered to.
#[async_trait]
pub trait Notifier: Send + Sync {
    /// Short name for logs and metrics.
    fn name(&self) -> &str;
    /// Alerts below this severity are not delivered here.
    fn min_severity(&self) -> Severity;
    /// Deliver one alert. Errors are logged by the dispatcher and never propagate into trading.
    async fn notify(&self, alert: &Alert) -> anyhow::Result<()>;
}

/// One-line human rendering shared by the text-based notifiers.
fn render_text(alert: &Alert) -> String {
    let sev = match alert.severity {
        Severity::Info => "INFO",
        Severity::Warning => "WARNING",
        Severity::Critical => "CRITICAL",
    };
    format!(
        "[{sev}] {} - {} ({})",
        alert.source,
        alert.message,
        alert.at.to_rfc3339()
    )
}

/// Writes alerts to the `tracing` log.
#[derive(Debug, Clone)]
pub struct LogNotifier {
    min: Severity,
}

impl LogNotifier {
    /// Notifier forwarding alerts of at least `min`.
    pub fn new(min: Severity) -> Self {
        LogNotifier { min }
    }
}

#[async_trait]
impl Notifier for LogNotifier {
    fn name(&self) -> &str {
        "log"
    }
    fn min_severity(&self) -> Severity {
        self.min
    }
    async fn notify(&self, alert: &Alert) -> anyhow::Result<()> {
        let id = alert.id.to_string();
        match alert.severity {
            Severity::Info => {
                tracing::info!(alert_id = %id, source = %alert.source, "{}", alert.message)
            }
            Severity::Warning => {
                tracing::warn!(alert_id = %id, source = %alert.source, "{}", alert.message)
            }
            Severity::Critical => {
                tracing::error!(alert_id = %id, source = %alert.source, "{}", alert.message)
            }
        }
        Ok(())
    }
}

/// Telegram Bot API `sendMessage`. The token never appears in errors or logs.
pub struct TelegramNotifier {
    http: Arc<dyn HttpClient>,
    token: String,
    chat_id: String,
    min: Severity,
    api_base: String,
}

impl TelegramNotifier {
    /// Notifier posting to `https://api.telegram.org`.
    pub fn new(http: Arc<dyn HttpClient>, token: String, chat_id: String, min: Severity) -> Self {
        TelegramNotifier {
            http,
            token,
            chat_id,
            min,
            api_base: "https://api.telegram.org".into(),
        }
    }

    /// Override the API base URL (tests, self-hosted Bot API server).
    pub fn with_api_base(mut self, base: impl Into<String>) -> Self {
        self.api_base = base.into();
        self
    }

    fn scrub(&self, s: impl std::fmt::Display) -> String {
        let s = s.to_string();
        if self.token.is_empty() {
            s
        } else {
            s.replace(&self.token, "***")
        }
    }
}

impl std::fmt::Debug for TelegramNotifier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TelegramNotifier")
            .field("min", &self.min)
            .finish_non_exhaustive()
    }
}

#[async_trait]
impl Notifier for TelegramNotifier {
    fn name(&self) -> &str {
        "telegram"
    }
    fn min_severity(&self) -> Severity {
        self.min
    }
    async fn notify(&self, alert: &Alert) -> anyhow::Result<()> {
        let url = format!(
            "{}/bot{}/sendMessage",
            self.api_base.trim_end_matches('/'),
            self.token
        );
        // Telegram caps messages at 4096 characters.
        let text: String = render_text(alert).chars().take(4000).collect();
        let body =
            json!({ "chat_id": self.chat_id, "text": text, "disable_web_page_preview": true });
        let resp = self.http.post_json(&url, &[], &body).await.map_err(|e| {
            anyhow::anyhow!("telegram request failed: {}", self.scrub(format!("{e:#}")))
        })?;
        anyhow::ensure!(resp.is_success(), "telegram returned HTTP {}", resp.status);
        Ok(())
    }
}

/// POSTs the alert as JSON (`{"text": ..., "alert": {...}}`) to a webhook URL.
pub struct WebhookNotifier {
    http: Arc<dyn HttpClient>,
    url: String,
    bearer: Option<String>,
    min: Severity,
}

impl WebhookNotifier {
    /// Notifier posting to `url`, optionally with a bearer token.
    pub fn new(
        http: Arc<dyn HttpClient>,
        url: String,
        bearer: Option<String>,
        min: Severity,
    ) -> Self {
        WebhookNotifier {
            http,
            url,
            bearer,
            min,
        }
    }
}

impl std::fmt::Debug for WebhookNotifier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WebhookNotifier")
            .field("min", &self.min)
            .finish_non_exhaustive()
    }
}

#[async_trait]
impl Notifier for WebhookNotifier {
    fn name(&self) -> &str {
        "webhook"
    }
    fn min_severity(&self) -> Severity {
        self.min
    }
    async fn notify(&self, alert: &Alert) -> anyhow::Result<()> {
        let body = json!({ "text": render_text(alert), "alert": alert });
        let mut headers = Vec::new();
        if let Some(t) = &self.bearer {
            headers.push(("Authorization".to_string(), format!("Bearer {t}")));
        }
        // The URL may itself be a secret (Slack-style); keep it out of the error.
        let resp = self
            .http
            .post_json(&self.url, &headers, &body)
            .await
            .map_err(|e| {
                anyhow::anyhow!(
                    "webhook request failed: {}",
                    format!("{e:#}").replace(&self.url, "<url>")
                )
            })?;
        anyhow::ensure!(resp.is_success(), "webhook returned HTTP {}", resp.status);
        Ok(())
    }
}

/// Build the notifiers enabled in `cfg`, reading secrets from the process environment.
/// A missing variable for an enabled notifier is an error (fail at start-up, not at 3 a.m.).
pub fn build_notifiers(
    cfg: &NotifierConfig,
    http: Arc<dyn HttpClient>,
) -> anyhow::Result<Vec<Arc<dyn Notifier>>> {
    build_notifiers_with(cfg, http, &|k| {
        std::env::var(k).ok().filter(|v| !v.trim().is_empty())
    })
}

/// [`build_notifiers`] with an injectable environment lookup.
pub fn build_notifiers_with(
    cfg: &NotifierConfig,
    http: Arc<dyn HttpClient>,
    env: &dyn Fn(&str) -> Option<String>,
) -> anyhow::Result<Vec<Arc<dyn Notifier>>> {
    let need =
        |name: &str| env(name).with_context(|| format!("environment variable {name} is not set"));
    let mut out: Vec<Arc<dyn Notifier>> = Vec::new();
    if cfg.log.enabled {
        out.push(Arc::new(LogNotifier::new(cfg.log.min_severity)));
    }
    if cfg.telegram.enabled {
        let token = need(&cfg.telegram.token_env).context("telegram notifier enabled")?;
        let chat = need(&cfg.telegram.chat_id_env).context("telegram notifier enabled")?;
        out.push(Arc::new(TelegramNotifier::new(
            http.clone(),
            token,
            chat,
            cfg.telegram.min_severity,
        )));
    }
    if cfg.webhook.enabled {
        let url = need(&cfg.webhook.url_env).context("webhook notifier enabled")?;
        let bearer = match &cfg.webhook.bearer_token_env {
            Some(name) => Some(need(name).context("webhook notifier enabled")?),
            None => None,
        };
        out.push(Arc::new(WebhookNotifier::new(
            http,
            url,
            bearer,
            cfg.webhook.min_severity,
        )));
    }
    Ok(out)
}

/// Outcome of [`AlertRateLimiter::admit`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Admission {
    /// Emit the alert; `suppressed` similar alerts were dropped since the previous emission.
    Emit {
        /// Number of suppressed alerts since the last emission under this key.
        suppressed: u32,
    },
    /// Drop it.
    Suppress,
}

/// Per-key alert rate limiter driven by the injected clock (so replays are deterministic).
#[derive(Debug)]
pub struct AlertRateLimiter {
    window: ChronoDuration,
    state: Mutex<BTreeMap<String, (Timestamp, u32)>>,
}

const MAX_LIMITER_KEYS: usize = 1024;

impl AlertRateLimiter {
    /// Allow one alert per key per `window`.
    pub fn new(window: ChronoDuration) -> Self {
        AlertRateLimiter {
            window,
            state: Mutex::new(BTreeMap::new()),
        }
    }

    /// Decide whether an alert under `key` may be emitted at `now`.
    pub fn admit(&self, key: &str, now: Timestamp) -> Admission {
        let Ok(mut g) = self.state.lock() else {
            return Admission::Emit { suppressed: 0 }; // never lose an alert because of a poisoned lock
        };
        if let Some((last, suppressed)) = g.get_mut(key) {
            if now - *last < self.window && now >= *last {
                *suppressed = suppressed.saturating_add(1);
                return Admission::Suppress;
            }
            let n = *suppressed;
            *last = now;
            *suppressed = 0;
            return Admission::Emit { suppressed: n };
        }
        if g.len() >= MAX_LIMITER_KEYS {
            // Evict the stalest key to bound memory.
            if let Some(oldest) = g
                .iter()
                .min_by_key(|(_, (t, _))| *t)
                .map(|(k, _)| k.clone())
            {
                g.remove(&oldest);
            }
        }
        g.insert(key.to_string(), (now, 0));
        Admission::Emit { suppressed: 0 }
    }
}

/// Fans an alert out to every notifier whose threshold it meets. Failures and timeouts are logged
/// and swallowed: alerting must never take the pipeline down.
pub struct AlertDispatcher {
    notifiers: Vec<Arc<dyn Notifier>>,
    timeout: Duration,
}

impl AlertDispatcher {
    /// Dispatcher with a per-notifier delivery timeout.
    pub fn new(notifiers: Vec<Arc<dyn Notifier>>, timeout: Duration) -> Self {
        AlertDispatcher { notifiers, timeout }
    }

    /// Deliver `alert`; returns the number of notifiers that failed.
    pub async fn dispatch(&self, alert: &Alert) -> usize {
        let mut failed = 0;
        for n in self
            .notifiers
            .iter()
            .filter(|n| alert.severity >= n.min_severity())
        {
            match tokio::time::timeout(self.timeout, n.notify(alert)).await {
                Ok(Ok(())) => {}
                Ok(Err(e)) => {
                    failed += 1;
                    tracing::warn!(notifier = n.name(), error = %format!("{e:#}"), "notifier failed");
                }
                Err(_) => {
                    failed += 1;
                    tracing::warn!(notifier = n.name(), "notifier timed out");
                }
            }
        }
        failed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use at_core::testkit::t0;
    use at_core::{CannedHttp, HttpResponse};

    fn alert(sev: Severity) -> Alert {
        Alert::new(t0(), sev, "test.src", "something broke")
    }

    #[tokio::test]
    async fn telegram_request_shape_and_threshold() {
        let http = Arc::new(CannedHttp::new());
        http.push(
            "https://api.telegram.org/bot",
            HttpResponse::ok("{\"ok\":true}"),
        );
        let n = TelegramNotifier::new(
            http.clone(),
            "TOKEN123".into(),
            "42".into(),
            Severity::Warning,
        );
        assert_eq!(n.min_severity(), Severity::Warning);
        n.notify(&alert(Severity::Critical)).await.unwrap();
        let reqs = http.requests();
        assert_eq!(reqs.len(), 1);
        assert_eq!(
            reqs[0].url,
            "https://api.telegram.org/botTOKEN123/sendMessage"
        );
        let body = reqs[0].body.as_ref().unwrap();
        assert_eq!(body["chat_id"], "42");
        assert!(body["text"]
            .as_str()
            .unwrap()
            .starts_with("[CRITICAL] test.src - something broke"));
    }

    #[tokio::test]
    async fn telegram_errors_do_not_leak_the_token() {
        struct Failing;
        #[async_trait]
        impl HttpClient for Failing {
            async fn get(&self, _: &str, _: &[(String, String)]) -> anyhow::Result<HttpResponse> {
                anyhow::bail!("unused")
            }
            async fn post_json(
                &self,
                url: &str,
                _: &[(String, String)],
                _: &serde_json::Value,
            ) -> anyhow::Result<HttpResponse> {
                anyhow::bail!("error sending request for url ({url})")
            }
        }
        let n = TelegramNotifier::new(
            Arc::new(Failing),
            "SECRET-TOKEN".into(),
            "1".into(),
            Severity::Info,
        );
        let err = format!("{:#}", n.notify(&alert(Severity::Info)).await.unwrap_err());
        assert!(!err.contains("SECRET-TOKEN"), "{err}");
        assert!(err.contains("***"));

        let http = Arc::new(CannedHttp::new());
        http.push(
            "https://api.telegram.org/bot",
            HttpResponse {
                status: 401,
                body: "no".into(),
                headers: Default::default(),
            },
        );
        let n = TelegramNotifier::new(http, "SECRET-TOKEN".into(), "1".into(), Severity::Info);
        let err = n
            .notify(&alert(Severity::Info))
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("401") && !err.contains("SECRET-TOKEN"));
    }

    #[tokio::test]
    async fn webhook_posts_json_with_bearer() {
        let http = Arc::new(CannedHttp::new());
        http.push("https://hooks.example/x", HttpResponse::ok(""));
        let n = WebhookNotifier::new(
            http.clone(),
            "https://hooks.example/x".into(),
            Some("tok".into()),
            Severity::Critical,
        );
        let a = alert(Severity::Critical);
        n.notify(&a).await.unwrap();
        let r = &http.requests()[0];
        assert!(r
            .headers
            .contains(&("Authorization".to_string(), "Bearer tok".to_string())));
        let body = r.body.as_ref().unwrap();
        assert_eq!(body["alert"]["message"], "something broke");
        assert_eq!(body["alert"]["severity"], "critical");
        assert!(body["text"].as_str().unwrap().contains("CRITICAL"));
    }

    #[tokio::test]
    async fn dispatcher_applies_thresholds_and_swallows_failures() {
        let http = Arc::new(CannedHttp::new());
        http.push("https://hooks.example/x", HttpResponse::ok(""));
        let hook = WebhookNotifier::new(
            http.clone(),
            "https://hooks.example/x".into(),
            None,
            Severity::Critical,
        );
        let bad = TelegramNotifier::new(
            Arc::new(CannedHttp::new()),
            "t".into(),
            "c".into(),
            Severity::Info,
        );
        let d = AlertDispatcher::new(
            vec![
                Arc::new(LogNotifier::new(Severity::Info)),
                Arc::new(hook),
                Arc::new(bad),
            ],
            Duration::from_secs(1),
        );
        // Warning: log + (failing) telegram; webhook is above its threshold.
        assert_eq!(d.dispatch(&alert(Severity::Warning)).await, 1);
        assert!(http.requests().is_empty());
        assert_eq!(d.dispatch(&alert(Severity::Critical)).await, 1);
        assert_eq!(http.requests().len(), 1);
    }

    #[test]
    fn build_notifiers_reads_env_and_fails_closed() {
        let http: Arc<dyn HttpClient> = Arc::new(CannedHttp::new());
        let mut cfg = NotifierConfig::default();
        let none = |_: &str| None;
        let ns = build_notifiers_with(&cfg, http.clone(), &none).unwrap();
        assert_eq!(ns.iter().map(|n| n.name()).collect::<Vec<_>>(), ["log"]);

        cfg.telegram.enabled = true;
        let err = format!(
            "{:#}",
            build_notifiers_with(&cfg, http.clone(), &none)
                .err()
                .unwrap()
        );
        assert!(err.contains("TELEGRAM_BOT_TOKEN"), "{err}");

        let env = |k: &str| match k {
            "TELEGRAM_BOT_TOKEN" => Some("t".to_string()),
            "TELEGRAM_CHAT_ID" => Some("c".to_string()),
            _ => None,
        };
        let ns = build_notifiers_with(&cfg, http.clone(), &env).unwrap();
        assert_eq!(
            ns.iter().map(|n| n.name()).collect::<Vec<_>>(),
            ["log", "telegram"]
        );

        cfg.webhook.enabled = true;
        assert!(build_notifiers_with(&cfg, http, &env).is_err());
    }

    #[test]
    fn rate_limiter_suppresses_within_window_and_reports_counts() {
        let rl = AlertRateLimiter::new(ChronoDuration::seconds(60));
        let t = t0();
        assert_eq!(rl.admit("k", t), Admission::Emit { suppressed: 0 });
        assert_eq!(
            rl.admit("k", t + ChronoDuration::seconds(10)),
            Admission::Suppress
        );
        assert_eq!(
            rl.admit("k", t + ChronoDuration::seconds(59)),
            Admission::Suppress
        );
        assert_eq!(
            rl.admit("other", t + ChronoDuration::seconds(5)),
            Admission::Emit { suppressed: 0 }
        );
        assert_eq!(
            rl.admit("k", t + ChronoDuration::seconds(61)),
            Admission::Emit { suppressed: 2 }
        );
        assert_eq!(
            rl.admit("k", t + ChronoDuration::seconds(62)),
            Admission::Suppress
        );
    }

    #[test]
    fn rate_limiter_is_bounded() {
        let rl = AlertRateLimiter::new(ChronoDuration::seconds(60));
        for i in 0..(MAX_LIMITER_KEYS + 50) {
            rl.admit(&format!("k{i}"), t0() + ChronoDuration::seconds(i as i64));
        }
        assert!(rl.state.lock().unwrap().len() <= MAX_LIMITER_KEYS);
    }
}
