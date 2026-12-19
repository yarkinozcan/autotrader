//! Scripted LLM double for tests: returns queued responses in order and records requests.

use std::collections::VecDeque;
use std::sync::Mutex;

use async_trait::async_trait;
use serde_json::Value;

use super::{LlmClient, LlmRequest, LlmResponse};

/// Test double implementing [`LlmClient`]. Responses are consumed FIFO; an empty queue is an error.
#[derive(Debug)]
pub struct ScriptedLlm {
    queue: Mutex<VecDeque<Result<Value, String>>>,
    requests: Mutex<Vec<LlmRequest>>,
    model: String,
}

impl Default for ScriptedLlm {
    fn default() -> Self {
        Self::new()
    }
}

impl ScriptedLlm {
    /// Empty script; responses report model `"scripted"`.
    pub fn new() -> Self {
        ScriptedLlm {
            queue: Mutex::new(VecDeque::new()),
            requests: Mutex::new(Vec::new()),
            model: "scripted".into(),
        }
    }

    /// Queue a successful structured response.
    pub fn push_json(&self, v: Value) -> &Self {
        self.queue
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push_back(Ok(v));
        self
    }

    /// Queue a transport-level failure.
    pub fn push_error(&self, msg: &str) -> &Self {
        self.queue
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push_back(Err(msg.to_string()));
        self
    }

    /// Requests received so far, in order.
    pub fn requests(&self) -> Vec<LlmRequest> {
        self.requests
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Number of queued responses not yet consumed.
    pub fn remaining(&self) -> usize {
        self.queue.lock().unwrap_or_else(|e| e.into_inner()).len()
    }
}

#[async_trait]
impl LlmClient for ScriptedLlm {
    async fn complete_json(&self, req: LlmRequest) -> anyhow::Result<LlmResponse> {
        self.requests
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(req);
        let next = self
            .queue
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pop_front();
        match next {
            Some(Ok(json)) => Ok(LlmResponse {
                json,
                model: self.model.clone(),
            }),
            Some(Err(msg)) => Err(anyhow::anyhow!(msg)),
            None => Err(anyhow::anyhow!("ScriptedLlm: no response queued")),
        }
    }
}
