//! Local model served by Ollama (`POST /api/chat` with a JSON-schema `format`).
//!
//! Ollama constrains decoding to the schema, so the reply is the structured object itself.
//! The same model serves both tiers. "Thinking" output is turned off: the council needs the
//! object, not a reasoning transcript, and thinking tokens would eat the output budget.

use std::sync::Arc;

use async_trait::async_trait;
use at_core::HttpClient;
use serde::Deserialize;
use serde_json::{json, Value};

use super::{LlmClient, LlmRequest, LlmResponse};
use crate::config::LlmConfig;

/// Ollama chat client.
pub struct OllamaClient {
    http: Arc<dyn HttpClient>,
    endpoint: String,
    model: String,
}

#[derive(Deserialize)]
struct ChatResponse {
    #[serde(default)]
    model: Option<String>,
    message: Option<ChatMessage>,
    #[serde(default)]
    done_reason: Option<String>,
    #[serde(default)]
    error: Option<String>,
}

#[derive(Deserialize)]
struct ChatMessage {
    #[serde(default)]
    content: String,
}

fn truncate(s: &str, max: usize) -> String {
    s.chars().take(max).collect()
}

/// Some models wrap JSON in a ```json fence despite the format constraint; strip it.
fn strip_fence(s: &str) -> &str {
    let t = s.trim();
    let t = t
        .strip_prefix("```json")
        .or_else(|| t.strip_prefix("```"))
        .unwrap_or(t);
    t.strip_suffix("```").unwrap_or(t).trim()
}

impl OllamaClient {
    pub fn new(cfg: &LlmConfig, http: Arc<dyn HttpClient>) -> Self {
        OllamaClient {
            http,
            endpoint: format!("{}/api/chat", cfg.ollama_url.trim_end_matches('/')),
            model: cfg.ollama_model.clone(),
        }
    }

    pub(crate) fn build_body(&self, req: &LlmRequest) -> Value {
        json!({
            "model": self.model,
            "stream": false,
            "think": false,
            "format": req.schema,
            "messages": [
                {"role": "system", "content": req.system},
                {"role": "user", "content": format!(
                    "{}\n\nRespond with one JSON object that matches the schema named {}.",
                    req.user, req.schema_name
                )},
            ],
            "options": {"temperature": 0, "num_predict": req.max_tokens},
        })
    }

    pub(crate) fn parse_response(&self, body: &str) -> anyhow::Result<LlmResponse> {
        let parsed: ChatResponse = serde_json::from_str(body)
            .map_err(|e| anyhow::anyhow!("ollama: unparseable response: {e}"))?;
        if let Some(err) = parsed.error {
            anyhow::bail!("ollama: {}", truncate(&err, 300));
        }
        if parsed.done_reason.as_deref() == Some("length") {
            anyhow::bail!("ollama: output truncated (done_reason=length)");
        }
        let content = parsed.message.map(|m| m.content).unwrap_or_default();
        let json: Value = serde_json::from_str(strip_fence(&content)).map_err(|e| {
            anyhow::anyhow!(
                "ollama: reply is not JSON ({e}): {}",
                truncate(&content, 200)
            )
        })?;
        anyhow::ensure!(json.is_object(), "ollama: reply is not a JSON object");
        Ok(LlmResponse {
            json,
            model: format!(
                "ollama:{}",
                parsed.model.unwrap_or_else(|| self.model.clone())
            ),
        })
    }
}

#[async_trait]
impl LlmClient for OllamaClient {
    async fn complete_json(&self, req: LlmRequest) -> anyhow::Result<LlmResponse> {
        let headers = vec![("content-type".to_string(), "application/json".to_string())];
        let resp = self
            .http
            .post_json(&self.endpoint, &headers, &self.build_body(&req))
            .await
            .map_err(|e| {
                e.context(format!(
                    "ollama: cannot reach {} (is Ollama running?)",
                    self.endpoint
                ))
            })?;
        if resp.status == 404 {
            anyhow::bail!(
                "ollama: model {} not found; run `ollama pull {}`",
                self.model,
                self.model
            );
        }
        if !resp.is_success() {
            anyhow::bail!(
                "ollama: HTTP {}: {}",
                resp.status,
                truncate(&resp.body, 300)
            );
        }
        self.parse_response(&resp.body)
    }
}

#[cfg(test)]
mod tests {
    use at_core::{CannedHttp, HttpResponse};

    use super::super::LlmTier;
    use super::*;

    const URL: &str = "http://127.0.0.1:11434/api/chat";

    fn req() -> LlmRequest {
        LlmRequest {
            tier: LlmTier::Deep,
            system: "sys".into(),
            user: "usr".into(),
            schema_name: "triage_result".into(),
            schema: json!({"type": "object", "properties": {"x": {"type": "number"}}}),
            max_tokens: 500,
        }
    }

    fn client(http: Arc<CannedHttp>) -> OllamaClient {
        let cfg = LlmConfig {
            provider: crate::config::LlmProvider::Ollama,
            ..LlmConfig::default()
        };
        OllamaClient::new(&cfg, http)
    }

    #[tokio::test]
    async fn request_shape_and_parse() {
        let http = Arc::new(CannedHttp::new());
        http.push(
            URL,
            HttpResponse::ok(
                json!({"model": "qwen3:14b", "message": {"role": "assistant", "content": "{\"x\": 1}"}, "done_reason": "stop", "done": true})
                    .to_string(),
            ),
        );
        let out = client(http.clone()).complete_json(req()).await.unwrap();
        assert_eq!(out.json, json!({"x": 1}));
        assert_eq!(out.model, "ollama:qwen3:14b");
        let body = http.requests()[0].body.clone().unwrap();
        assert_eq!(body["model"], "qwen3:14b");
        assert_eq!(body["stream"], false);
        assert_eq!(body["think"], false);
        assert_eq!(body["format"]["type"], "object");
        assert_eq!(body["messages"][0]["role"], "system");
        assert_eq!(body["options"]["num_predict"], 500);
    }

    #[tokio::test]
    async fn fenced_json_is_accepted() {
        let http = Arc::new(CannedHttp::new());
        http.push(
            URL,
            HttpResponse::ok(
                json!({"message": {"content": "```json\n{\"x\": 2}\n```"}}).to_string(),
            ),
        );
        assert_eq!(
            client(http).complete_json(req()).await.unwrap().json,
            json!({"x": 2})
        );
    }

    #[tokio::test]
    async fn errors_fail_closed() {
        for (resp, needle) in [
            (
                HttpResponse::ok(
                    json!({"message": {"content": "{\"x\": 1"}, "done_reason": "length"})
                        .to_string(),
                ),
                "truncated",
            ),
            (
                HttpResponse::ok(json!({"message": {"content": "not json"}}).to_string()),
                "not JSON",
            ),
            (
                HttpResponse::ok(json!({"message": {"content": "[1,2]"}}).to_string()),
                "not a JSON object",
            ),
            (
                HttpResponse::ok(json!({"error": "model failed to load"}).to_string()),
                "failed to load",
            ),
            (
                HttpResponse {
                    status: 404,
                    body: String::new(),
                    headers: Default::default(),
                },
                "ollama pull",
            ),
            (
                HttpResponse {
                    status: 500,
                    body: "boom".into(),
                    headers: Default::default(),
                },
                "HTTP 500",
            ),
        ] {
            let http = Arc::new(CannedHttp::new());
            http.push(URL, resp);
            let err = client(http)
                .complete_json(req())
                .await
                .unwrap_err()
                .to_string();
            assert!(err.contains(needle), "{err} should contain {needle}");
        }
    }
}
