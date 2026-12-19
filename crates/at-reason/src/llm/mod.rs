//! LLM abstraction: one structured-JSON completion call, three backends.

mod anthropic;
mod ollama;
mod rule_based;
mod scripted;

use std::sync::Arc;

use async_trait::async_trait;
use at_core::HttpClient;
use serde_json::Value;

pub use anthropic::AnthropicClient;
pub use ollama::OllamaClient;
pub use rule_based::RuleBasedLlm;
pub use scripted::ScriptedLlm;

use crate::config::{LlmConfig, LlmProvider};

/// Which model class to use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LlmTier {
    /// Cheap and fast: triage.
    Fast,
    /// Stronger: specialists and devil's advocate.
    Deep,
}

/// One structured completion request.
#[derive(Debug, Clone, PartialEq)]
pub struct LlmRequest {
    /// Model class.
    pub tier: LlmTier,
    /// System prompt (trusted instructions).
    pub system: String,
    /// User message (contains untrusted text only inside delimited blocks).
    pub user: String,
    /// Name of the output schema / forced tool (`[A-Za-z0-9_-]{1,64}`).
    pub schema_name: String,
    /// JSON schema of the expected output (an object schema).
    pub schema: Value,
    /// Output token cap.
    pub max_tokens: u32,
}

/// A structured completion.
#[derive(Debug, Clone, PartialEq)]
pub struct LlmResponse {
    /// The model's structured output. Untrusted until validated by the caller.
    pub json: Value,
    /// Model id that produced it.
    pub model: String,
}

/// Backend for structured completions.
#[async_trait]
pub trait LlmClient: Send + Sync {
    /// Run the request and return the structured output. Errors cover transport failures,
    /// non-success statuses, truncated output and missing structured output.
    async fn complete_json(&self, req: LlmRequest) -> anyhow::Result<LlmResponse>;
}

/// Build the configured backend. For `anthropic` the API key is read from the environment
/// variable named by `api_key_env`; a missing or empty key is an error.
pub fn build_llm(cfg: &LlmConfig, http: Arc<dyn HttpClient>) -> anyhow::Result<Arc<dyn LlmClient>> {
    match cfg.provider {
        LlmProvider::RuleBased => Ok(Arc::new(RuleBasedLlm::new())),
        LlmProvider::Ollama => Ok(Arc::new(OllamaClient::new(cfg, http))),
        LlmProvider::Anthropic => {
            let key = std::env::var(&cfg.api_key_env).map_err(|_| {
                anyhow::anyhow!("environment variable {} is not set", cfg.api_key_env)
            })?;
            if key.trim().is_empty() {
                anyhow::bail!("environment variable {} is empty", cfg.api_key_env);
            }
            Ok(Arc::new(AnthropicClient::new(
                cfg,
                key.trim().to_string(),
                http,
            )))
        }
    }
}

#[cfg(test)]
mod tests {
    use at_core::CannedHttp;

    use super::*;

    #[test]
    fn rule_based_needs_no_key() {
        assert!(build_llm(&LlmConfig::default(), Arc::new(CannedHttp::new())).is_ok());
    }

    #[test]
    fn anthropic_requires_env_key() {
        let cfg = LlmConfig {
            provider: LlmProvider::Anthropic,
            api_key_env: "AT_REASON_TEST_KEY_DEFINITELY_UNSET".into(),
            ..LlmConfig::default()
        };
        let err = build_llm(&cfg, Arc::new(CannedHttp::new()))
            .err()
            .unwrap()
            .to_string();
        assert!(err.contains("AT_REASON_TEST_KEY_DEFINITELY_UNSET"), "{err}");
    }
}
