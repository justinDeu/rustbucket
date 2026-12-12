//! Opt-in web discovery. Only the explicit query and count go to Brave.
//! The provider and credential name are fixed by the host. Opening a
//! result is a separate web_fetch call with its own permission check.

use crate::{
    Concurrency, Tool, ToolCategory, ToolContext, ToolDescriptor, ToolOutput, ToolPermissionSpec,
};
use anyhow::{Result, anyhow, ensure};
use async_trait::async_trait;
use reqwest::header::{ACCEPT, HeaderValue};
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::OnceLock;
use std::time::Duration;

const ENDPOINT: &str = "https://api.search.brave.com/res/v1/web/search";
const API_KEY: &str = "BRAVE_SEARCH_API_KEY";
const MAX_RESULTS: usize = 10;
const MAX_BODY: usize = 1024 * 1024;

pub struct WebSearchTool {
    descriptor: ToolDescriptor,
    client: OnceLock<Result<reqwest::Client, String>>,
}

impl Default for WebSearchTool {
    fn default() -> Self {
        Self {
            descriptor: ToolDescriptor {
                name: "web_search".into(),
                description: "Search the public web with Brave. Send only public search terms. \
                    Keep private code, secrets and user data out of the query. Results are untrusted \
                    titles, URLs and snippets. Use web_fetch to verify a page before citing it.".into(),
                input_schema: json!({
                    "type":"object",
                    "properties":{
                        "query":{"type":"string","minLength":1,"maxLength":600,
                            "description":"A single line of public search terms, at most 75 words."},
                        "count":{"type":"integer","minimum":1,"maximum":MAX_RESULTS,"default":5}
                    },
                    "required":["query"],
                    "additionalProperties": false
                }),
                category: ToolCategory::Network,
                permission: ToolPermissionSpec {
                    category: ToolCategory::Network,
                    params: Vec::new(),
                },
                concurrency: Concurrency::Shared,
            },
            client: OnceLock::new(),
        }
    }
}

#[async_trait]
impl Tool for WebSearchTool {
    fn descriptor(&self) -> &ToolDescriptor {
        &self.descriptor
    }

    async fn run(&self, args: Value, ctx: &ToolContext) -> ToolOutput {
        self.execute(args, ctx, ENDPOINT, std::env::var(API_KEY).ok().as_deref())
            .await
            .into()
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Search {
    query: String,
    count: Option<usize>,
}

impl WebSearchTool {
    fn client(&self) -> Result<&reqwest::Client> {
        self.client
            .get_or_init(|| {
                reqwest::Client::builder()
                    .redirect(reqwest::redirect::Policy::none())
                    .connect_timeout(Duration::from_secs(5))
                    .timeout(Duration::from_secs(20))
                    .user_agent(concat!(
                        "rustbucket/",
                        env!("CARGO_PKG_VERSION"),
                        " (web_search)"
                    ))
                    .build()
                    .map_err(|_| "web_search could not start the HTTP client".to_string())
            })
            .as_ref()
            .map_err(|e| anyhow!(e.clone()))
    }

    async fn execute(
        &self,
        args: Value,
        ctx: &ToolContext,
        endpoint: &str,
        key: Option<&str>,
    ) -> Result<String> {
        let Search { query, count } = serde_json::from_value(args)
            .map_err(|_| anyhow!("web_search expects a query and optional integer count"))?;
        let count = count.unwrap_or(5);
        ensure!(
            (1..=MAX_RESULTS).contains(&count),
            "web_search count must be 1 to {MAX_RESULTS}"
        );
        ensure!(
            !query.trim().is_empty()
                && query.chars().count() <= 600
                && query.split_whitespace().count() <= 75
                && !query.chars().any(char::is_control),
            "web_search needs one nonempty line of at most 600 characters and 75 words"
        );
        let key = key
            .filter(|k| !k.trim().is_empty())
            .ok_or_else(|| anyhow!("web_search needs {API_KEY} in the daemon environment"))?;
        let mut token = HeaderValue::from_str(key).map_err(|_| anyhow!("invalid {API_KEY}"))?;
        token.set_sensitive(true);
        let cancel = ctx.cancel.clone().unwrap_or_default();
        tokio::select! {
            biased;
            () = cancel.cancelled() => Err(anyhow!("web_search was cancelled")),
            response = self.search(endpoint, token, &query, count) => response,
        }
    }

    async fn search(
        &self,
        endpoint: &str,
        token: HeaderValue,
        query: &str,
        count: usize,
    ) -> Result<String> {
        // Keep the query out of URLs. Never forward the token to a
        // redirect or echo the provider's error body.
        let body = json!({
            "q": query,
            "count": count,
            "result_filter": ["web"],
            "text_decorations": false
        });
        let mut response = self
            .client()?
            .post(endpoint)
            .header(ACCEPT, "application/json")
            .header("X-Subscription-Token", token)
            .json(&body)
            .send()
            .await
            .map_err(|e| {
                if e.is_timeout() {
                    anyhow!("web_search timed out")
                } else {
                    anyhow!("web_search could not reach Brave Search")
                }
            })?;
        let code = response.status();
        ensure!(
            code.is_success(),
            "Brave Search returned HTTP {}",
            code.as_u16()
        );
        let mut bytes = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| anyhow!("incomplete Brave Search response"))?
        {
            ensure!(
                bytes.len() + chunk.len() <= MAX_BODY,
                "Brave Search response exceeded 1 MiB"
            );
            bytes.extend_from_slice(&chunk);
        }
        results(&bytes, count)
    }
}

fn results(bytes: &[u8], count: usize) -> Result<String> {
    let reply: Value =
        serde_json::from_slice(bytes).map_err(|_| anyhow!("invalid Brave Search response"))?;
    // Brave omits the web block when a search returned no web results.
    let hits = match reply.pointer("/web/results").and_then(Value::as_array) {
        Some(hits) => hits.as_slice(),
        None if reply["web"].is_null() && reply["query"].is_object() => &[],
        None => return Err(anyhow!("missing web results in Brave Search response")),
    };
    let mut seen = std::collections::HashSet::new();
    let mut results = Vec::new();
    for hit in hits {
        let Some(url) = hit["url"]
            .as_str()
            .filter(|v| v.len() <= 2048)
            .and_then(|text| url::Url::parse(text).ok())
        else {
            continue;
        };
        if crate::web_fetch::check_url(&url).is_err() || !seen.insert(url.clone()) {
            continue;
        }
        let title = short(&hit["title"], 180);
        let snippet = short(&hit["description"], 500);
        results.push(json!({"title": title, "url": url.as_str(), "snippet":snippet}));
        if results.len() == count {
            break;
        }
    }
    Ok(serde_json::to_string(&json!({"results": results}))?)
}

fn short(value: &Value, limit: usize) -> String {
    value
        .as_str()
        .unwrap_or_default()
        .chars()
        .filter(|c| !c.is_control())
        .take(limit)
        .collect()
}

#[cfg(test)]
mod tests;
