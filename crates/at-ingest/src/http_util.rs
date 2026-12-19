//! HTTP helper shared by sources and feeds.

use at_core::HttpClient;

use crate::text;

/// Responses larger than this are rejected (a misbehaving endpoint must not exhaust memory).
pub const MAX_RESPONSE_BYTES: usize = 8 * 1024 * 1024;

/// GET `url` and return the body of a 2xx response. `label` prefixes errors. Every
/// occurrence of a string in `secrets` is scrubbed from error text, so tokens embedded in
/// URLs (Telegram) or echoed by upstream never reach logs.
pub async fn get_ok(
    http: &dyn HttpClient,
    label: &str,
    url: &str,
    headers: &[(String, String)],
    secrets: &[&str],
) -> anyhow::Result<String> {
    let resp = http.get(url, headers).await.map_err(|e| {
        anyhow::anyhow!(
            "{label}: request failed: {}",
            text::redact(&format!("{e:#}"), secrets)
        )
    })?;
    if !resp.is_success() {
        let snippet = text::truncate_chars(&resp.body, 200).replace(['\n', '\r'], " ");
        anyhow::bail!(
            "{label}: HTTP {} from upstream: {}",
            resp.status,
            text::redact(&snippet, secrets)
        );
    }
    if resp.body.len() > MAX_RESPONSE_BYTES {
        anyhow::bail!(
            "{label}: response of {} bytes exceeds the {MAX_RESPONSE_BYTES} byte limit",
            resp.body.len()
        );
    }
    Ok(resp.body)
}
