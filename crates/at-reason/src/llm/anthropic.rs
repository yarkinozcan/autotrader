//! Anthropic Messages API client with forced tool-use structured output.

use std::fmt;
use std::sync::Arc;

use async_trait::async_trait;
use at_core::HttpClient;
use serde::Deserialize;
use serde_json::{json, Value};

use super::{LlmClient, LlmRequest, LlmResponse, LlmTier};
use crate::config::LlmConfig;

/// Client for `POST {base_url}/v1/messages`.
///
/// Structured output is enforced by declaring exactly one tool whose `input_schema` is the
/// requested schema and forcing it with `tool_choice`. The API key is held privately and
/// redacted from `Debug`.
pub struct AnthropicClient {
    http: Arc<dyn HttpClient>,
    endpoint: String,
    api_key: String,
    version: String,
    fast_model: String,
    deep_model: String,
}

impl fmt::Debug for AnthropicClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AnthropicClient")
            .field("endpoint", &self.endpoint)
            .field("fast_model", &self.fast_model)
            .field("deep_model", &self.deep_model)
            .field("api_key", &"<redacted>")
            .finish()
    }
}

#[derive(Deserialize)]
struct ApiResponse {
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    stop_reason: Option<String>,
    #[serde(default)]
    content: Vec<ContentBlock>,
}

#[derive(Deserialize)]
#[serde(tag = "type")]
enum ContentBlock {
    #[serde(rename = "tool_use")]
    ToolUse { name: String, input: Value },
    #[serde(other)]
    Other,
}

fn valid_tool_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

fn truncate(s: &str, max: usize) -> String {
    s.chars().take(max).collect()
}

impl AnthropicClient {
    /// Create a client. `api_key` is the secret read from the environment by [`super::build_llm`].
    pub fn new(cfg: &LlmConfig, api_key: String, http: Arc<dyn HttpClient>) -> Self {
        AnthropicClient {
            http,
            endpoint: format!("{}/v1/messages", cfg.base_url.trim_end_matches('/')),
            api_key,
            version: cfg.anthropic_version.clone(),
            fast_model: cfg.fast_model.clone(),
            deep_model: cfg.deep_model.clone(),
        }
    }

    fn model_for(&self, tier: LlmTier) -> &str {
        match tier {
            LlmTier::Fast => &self.fast_model,
            LlmTier::Deep => &self.deep_model,
        }
    }

    pub(crate) fn build_body(&self, req: &LlmRequest) -> Value {
        json!({
            "model": self.model_for(req.tier),
            "max_tokens": req.max_tokens,
            "system": req.system,
            "messages": [{"role": "user", "content": req.user}],
            "tools": [{
                "name": req.schema_name,
                "description": "Return the structured result for this task.",
                "input_schema": req.schema,
            }],
            "tool_choice": {"type": "tool", "name": req.schema_name},
        })
    }

    pub(crate) fn parse_response(
        &self,
        body: &str,
        req: &LlmRequest,
    ) -> anyhow::Result<LlmResponse> {
        let parsed: ApiResponse = serde_json::from_str(body)
            .map_err(|e| anyhow::anyhow!("anthropic: unparseable response: {e}"))?;
        if let Some(reason) = parsed.stop_reason.as_deref() {
            if reason == "max_tokens" {
                anyhow::bail!("anthropic: output truncated (stop_reason=max_tokens)");
            }
            if reason == "refusal" {
                anyhow::bail!("anthropic: model refused (stop_reason=refusal)");
            }
        }
        let input = parsed.content.into_iter().find_map(|b| match b {
            ContentBlock::ToolUse { name, input } if name == req.schema_name => Some(input),
            _ => None,
        });
        match input {
            Some(json) if json.is_object() => Ok(LlmResponse {
                json,
                model: parsed
                    .model
                    .unwrap_or_else(|| self.model_for(req.tier).to_string()),
            }),
            Some(_) => anyhow::bail!("anthropic: tool_use input is not an object"),
            None => anyhow::bail!(
                "anthropic: response has no tool_use block for {}",
                req.schema_name
            ),
        }
    }
}

#[async_trait]
impl LlmClient for AnthropicClient {
    async fn complete_json(&self, req: LlmRequest) -> anyhow::Result<LlmResponse> {
        if !valid_tool_name(&req.schema_name) {
            anyhow::bail!("invalid schema name {:?}", req.schema_name);
        }
        let headers = vec![
            ("x-api-key".to_string(), self.api_key.clone()),
            ("anthropic-version".to_string(), self.version.clone()),
            ("content-type".to_string(), "application/json".to_string()),
        ];
        let resp = self
            .http
            .post_json(&self.endpoint, &headers, &self.build_body(&req))
            .await?;
        if !resp.is_success() {
            anyhow::bail!(
                "anthropic: HTTP {}: {}",
                resp.status,
                truncate(&resp.body, 300)
            );
        }
        self.parse_response(&resp.body, &req)
    }
}

#[cfg(test)]
mod tests {
    use at_core::{CannedHttp, HttpResponse};

    use super::*;

    const URL: &str = "https://api.anthropic.com/v1/messages";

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

    fn client(http: Arc<CannedHttp>) -> AnthropicClient {
        AnthropicClient::new(&LlmConfig::default(), "sk-test-secret".into(), http)
    }

    #[tokio::test]
    async fn request_shape_and_headers() {
        let http = Arc::new(CannedHttp::new());
        http.push(
            URL,
            HttpResponse::ok(
                json!({"model": "claude-sonnet-5-5", "stop_reason": "tool_use", "content": [
                    {"type": "text", "text": "thinking"},
                    {"type": "tool_use", "id": "t1", "name": "triage_result", "input": {"x": 1}}
                ]})
                .to_string(),
            ),
        );
        let out = client(http.clone()).complete_json(req()).await.unwrap();
        assert_eq!(out.json, json!({"x": 1}));
        assert_eq!(out.model, "claude-sonnet-5-5");

        let sent = http.requests();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].url, URL);
        let h = |k: &str| {
            sent[0]
                .headers
                .iter()
                .find(|(n, _)| n == k)
                .map(|(_, v)| v.clone())
        };
        assert_eq!(h("x-api-key").as_deref(), Some("sk-test-secret"));
        assert_eq!(h("anthropic-version").as_deref(), Some("2023-06-01"));
        assert_eq!(h("content-type").as_deref(), Some("application/json"));
        let body = sent[0].body.clone().unwrap();
        assert_eq!(body["model"], "claude-sonnet-5-5");
        assert_eq!(body["max_tokens"], 500);
        assert_eq!(body["system"], "sys");
        assert_eq!(
            body["messages"],
            json!([{"role": "user", "content": "usr"}])
        );
        assert_eq!(body["tools"][0]["name"], "triage_result");
        assert_eq!(body["tools"][0]["input_schema"]["type"], "object");
        assert_eq!(
            body["tool_choice"],
            json!({"type": "tool", "name": "triage_result"})
        );
    }

    #[tokio::test]
    async fn fast_tier_uses_fast_model() {
        let http = Arc::new(CannedHttp::new());
        http.push(
            URL,
            HttpResponse::ok(
                json!({"content": [{"type": "tool_use", "name": "triage_result", "input": {}}]})
                    .to_string(),
            ),
        );
        let mut r = req();
        r.tier = LlmTier::Fast;
        let out = client(http.clone()).complete_json(r).await.unwrap();
        assert_eq!(
            http.requests()[0].body.as_ref().unwrap()["model"],
            "claude-haiku-5-5"
        );
        assert_eq!(out.model, "claude-haiku-5-5");
    }

    async fn run_with(status: u16, body: &str) -> anyhow::Result<LlmResponse> {
        let http = Arc::new(CannedHttp::new());
        http.push(
            URL,
            HttpResponse {
                status,
                body: body.into(),
                headers: Default::default(),
            },
        );
        client(http).complete_json(req()).await
    }

    #[tokio::test]
    async fn error_cases_fail_closed() {
        let e = run_with(429, "rate limited").await.unwrap_err().to_string();
        assert!(e.contains("429") && e.contains("rate limited"), "{e}");
        let e = run_with(200, "not json").await.unwrap_err().to_string();
        assert!(e.contains("unparseable"), "{e}");
        let trunc = json!({"stop_reason": "max_tokens", "content": [{"type": "tool_use", "name": "triage_result", "input": {"x": 1}}]});
        let e = run_with(200, &trunc.to_string())
            .await
            .unwrap_err()
            .to_string();
        assert!(e.contains("max_tokens"), "{e}");
        let text_only = json!({"content": [{"type": "text", "text": "{\"x\":1}"}]});
        let e = run_with(200, &text_only.to_string())
            .await
            .unwrap_err()
            .to_string();
        assert!(e.contains("no tool_use"), "{e}");
        let wrong =
            json!({"content": [{"type": "tool_use", "name": "other_tool", "input": {"x": 1}}]});
        assert!(run_with(200, &wrong.to_string()).await.is_err());
        let not_obj =
            json!({"content": [{"type": "tool_use", "name": "triage_result", "input": [1]}]});
        assert!(run_with(200, &not_obj.to_string()).await.is_err());
    }

    #[tokio::test]
    async fn rejects_bad_schema_name_without_calling() {
        let http = Arc::new(CannedHttp::new());
        let mut r = req();
        r.schema_name = "bad name!".into();
        assert!(client(http.clone()).complete_json(r).await.is_err());
        assert!(http.requests().is_empty());
    }

    #[test]
    fn debug_redacts_key() {
        let c = client(Arc::new(CannedHttp::new()));
        let s = format!("{c:?}");
        assert!(!s.contains("sk-test-secret"));
    }
}
