//! GitHub global security advisories (`GET /advisories`). Always `SourceKind::Research`.

use std::time::Duration;

use async_trait::async_trait;
use at_core::{RawItem, Source, SourceKind};
use chrono::DateTime;
use serde_json::Value;

use super::common::{meta, Candidate, SourceCore};
use crate::config::GithubAdvisoriesConfig;
use crate::runtime::IngestRuntime;

/// Polls the advisory database, optionally filtered by ecosystem and keyword.
pub struct GithubAdvisoriesSource {
    core: SourceCore,
    url: String,
    token: Option<String>,
    ecosystems: Vec<String>,
    keywords: Vec<String>,
}

impl GithubAdvisoriesSource {
    /// `token` is the already-resolved secret (from `token_env`), if any.
    pub fn new(
        cfg: &GithubAdvisoriesConfig,
        token: Option<String>,
        rt: &IngestRuntime,
    ) -> anyhow::Result<Self> {
        anyhow::ensure!(
            (1..=100).contains(&cfg.per_page),
            "github_advisories '{}': per_page must be in 1..=100",
            cfg.id
        );
        Ok(GithubAdvisoriesSource {
            core: SourceCore::new(&cfg.id, SourceKind::Research, cfg.poll_secs, rt),
            url: format!("{}?per_page={}", cfg.base_url, cfg.per_page),
            token,
            ecosystems: cfg
                .ecosystems
                .iter()
                .map(|s| s.trim().to_lowercase())
                .filter(|s| !s.is_empty())
                .collect(),
            keywords: cfg
                .keywords
                .iter()
                .map(|s| s.trim().to_lowercase())
                .filter(|s| !s.is_empty())
                .collect(),
        })
    }

    fn matches(&self, adv: &Value) -> bool {
        let vulns = adv
            .get("vulnerabilities")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let pkg_field = |v: &Value, f: &str| {
            v.pointer(&format!("/package/{f}"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_lowercase()
        };
        if !self.ecosystems.is_empty()
            && !vulns
                .iter()
                .any(|v| self.ecosystems.contains(&pkg_field(v, "ecosystem")))
        {
            return false;
        }
        if self.keywords.is_empty() {
            return true;
        }
        let mut hay = String::new();
        for f in ["summary", "description"] {
            hay.push_str(
                &adv.get(f)
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_lowercase(),
            );
            hay.push(' ');
        }
        for v in vulns {
            hay.push_str(&pkg_field(v, "name"));
            hay.push(' ');
        }
        self.keywords.iter().any(|k| hay.contains(k.as_str()))
    }
}

#[async_trait]
impl Source for GithubAdvisoriesSource {
    fn id(&self) -> &str {
        &self.core.id
    }

    fn poll_interval(&self) -> Duration {
        self.core.interval
    }

    async fn poll(&self) -> anyhow::Result<Vec<RawItem>> {
        let mut headers = vec![
            (
                "Accept".to_string(),
                "application/vnd.github+json".to_string(),
            ),
            ("X-GitHub-Api-Version".to_string(), "2022-11-28".to_string()),
        ];
        let mut secrets = Vec::new();
        if let Some(t) = &self.token {
            headers.push(("Authorization".to_string(), format!("Bearer {t}")));
            secrets.push(t.as_str());
        }
        let json = self.core.fetch_json(&self.url, &headers, &secrets).await?;
        let list = json.as_array().ok_or_else(|| {
            anyhow::anyhow!("{}: expected a JSON array of advisories", self.core.id)
        })?;
        let mut cands = Vec::new();
        for adv in list.iter().filter(|a| self.matches(a)) {
            let s = |k: &str| adv.get(k).and_then(Value::as_str).unwrap_or("").to_string();
            let ghsa = s("ghsa_id");
            let url = Some(s("html_url")).filter(|u| !u.is_empty());
            let mut metadata = meta("github_advisories");
            for (k, f) in [
                ("ghsa_id", "ghsa_id"),
                ("cve_id", "cve_id"),
                ("severity", "severity"),
            ] {
                let v = s(f);
                if !v.is_empty() {
                    metadata.insert(k.into(), v);
                }
            }
            cands.push(Candidate {
                key: if ghsa.is_empty() {
                    url.clone().unwrap_or_default()
                } else {
                    ghsa
                },
                title: s("summary"),
                body: s("description"),
                url,
                published_at: DateTime::parse_from_rfc3339(&s("published_at"))
                    .ok()
                    .map(|d| d.to_utc()),
                author: None,
                lang: Some("en".into()),
                channel: None,
                metadata,
            });
        }
        Ok(self.core.finish(cands))
    }
}
