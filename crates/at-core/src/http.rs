//! Minimal HTTP abstraction so adapters and LLM clients are testable without a network.

use std::collections::{BTreeMap, VecDeque};
use std::sync::Mutex;
use std::time::Duration;

use async_trait::async_trait;

#[derive(Debug, Clone, PartialEq)]
pub struct HttpResponse {
    pub status: u16,
    pub body: String,
    pub headers: BTreeMap<String, String>,
}

impl HttpResponse {
    pub fn ok(body: impl Into<String>) -> Self {
        HttpResponse {
            status: 200,
            body: body.into(),
            headers: BTreeMap::new(),
        }
    }
    pub fn is_success(&self) -> bool {
        (200..300).contains(&self.status)
    }
}

#[async_trait]
pub trait HttpClient: Send + Sync {
    async fn get(&self, url: &str, headers: &[(String, String)]) -> anyhow::Result<HttpResponse>;
    async fn post_json(
        &self,
        url: &str,
        headers: &[(String, String)],
        body: &serde_json::Value,
    ) -> anyhow::Result<HttpResponse>;
}

/// Real client. Honours HTTPS_PROXY via the `system-proxy` feature.
pub struct ReqwestHttp {
    client: reqwest::Client,
}

impl ReqwestHttp {
    pub fn new(timeout: Duration, user_agent: &str) -> anyhow::Result<Self> {
        let client = reqwest::Client::builder()
            .timeout(timeout)
            .user_agent(user_agent)
            .build()?;
        Ok(ReqwestHttp { client })
    }

    async fn into_response(resp: reqwest::Response) -> anyhow::Result<HttpResponse> {
        let status = resp.status().as_u16();
        let headers = resp
            .headers()
            .iter()
            .filter_map(|(k, v)| {
                v.to_str()
                    .ok()
                    .map(|v| (k.as_str().to_lowercase(), v.to_string()))
            })
            .collect();
        let body = resp.text().await?;
        Ok(HttpResponse {
            status,
            body,
            headers,
        })
    }
}

#[async_trait]
impl HttpClient for ReqwestHttp {
    async fn get(&self, url: &str, headers: &[(String, String)]) -> anyhow::Result<HttpResponse> {
        let mut req = self.client.get(url);
        for (k, v) in headers {
            req = req.header(k, v);
        }
        Self::into_response(req.send().await?).await
    }

    async fn post_json(
        &self,
        url: &str,
        headers: &[(String, String)],
        body: &serde_json::Value,
    ) -> anyhow::Result<HttpResponse> {
        let mut req = self.client.post(url).json(body);
        for (k, v) in headers {
            req = req.header(k, v);
        }
        Self::into_response(req.send().await?).await
    }
}

/// Recorded request, for assertions in tests.
#[derive(Debug, Clone, PartialEq)]
pub struct RecordedRequest {
    pub method: String,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Option<serde_json::Value>,
}

/// Test double: responses are queued per URL prefix; the longest matching prefix wins.
/// A prefix with an empty queue returns 404.
#[derive(Debug, Default)]
pub struct CannedHttp {
    responses: Mutex<BTreeMap<String, VecDeque<HttpResponse>>>,
    requests: Mutex<Vec<RecordedRequest>>,
}

impl CannedHttp {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&self, url_prefix: &str, resp: HttpResponse) {
        self.responses
            .lock()
            .unwrap()
            .entry(url_prefix.to_string())
            .or_default()
            .push_back(resp);
    }

    pub fn requests(&self) -> Vec<RecordedRequest> {
        self.requests.lock().unwrap().clone()
    }

    fn next(&self, url: &str) -> anyhow::Result<HttpResponse> {
        let mut g = self.responses.lock().unwrap();
        let key = g
            .keys()
            .filter(|p| url.starts_with(p.as_str()))
            .max_by_key(|p| p.len())
            .cloned();
        match key {
            Some(k) => Ok(g
                .get_mut(&k)
                .and_then(|q| q.pop_front())
                .unwrap_or(HttpResponse {
                    status: 404,
                    body: String::new(),
                    headers: BTreeMap::new(),
                })),
            None => anyhow::bail!("CannedHttp: no response registered for {url}"),
        }
    }
}

#[async_trait]
impl HttpClient for CannedHttp {
    async fn get(&self, url: &str, headers: &[(String, String)]) -> anyhow::Result<HttpResponse> {
        self.requests.lock().unwrap().push(RecordedRequest {
            method: "GET".into(),
            url: url.into(),
            headers: headers.to_vec(),
            body: None,
        });
        self.next(url)
    }

    async fn post_json(
        &self,
        url: &str,
        headers: &[(String, String)],
        body: &serde_json::Value,
    ) -> anyhow::Result<HttpResponse> {
        self.requests.lock().unwrap().push(RecordedRequest {
            method: "POST".into(),
            url: url.into(),
            headers: headers.to_vec(),
            body: Some(body.clone()),
        });
        self.next(url)
    }
}
