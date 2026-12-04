//! Credential-free MCP declarations shared by both Lua hosts.
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Canonical spellings from the MCP file reader. Each declaration replaces a
/// whole server, never individual transport fields.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct ServerDeclaration {
    #[serde(rename = "type")]
    pub kind: Option<String>,
    pub command: Option<String>,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    pub cwd: Option<String>,
    pub url: Option<String>,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    pub headers_helper: Option<String>,
    pub oauth: Option<OAuthDeclaration>,
    pub enabled: Option<bool>,
    pub timeout: Option<u64>,
    pub startup_timeout: Option<u64>,
    #[serde(default)]
    pub include_tools: Vec<String>,
    #[serde(default)]
    pub exclude_tools: Vec<String>,
    pub trust_annotations: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct OAuthDeclaration {
    pub client_id: Option<String>,
    pub callback_port: Option<u16>,
    pub auth_server_metadata_url: Option<String>,
    #[serde(default)]
    pub scopes: Vec<String>,
}

impl ServerDeclaration {
    pub fn validate(&self) -> Result<(), String> {
        let stdio = self.command.as_ref().is_some_and(|s| !s.trim().is_empty());
        let http = self.url.as_ref().is_some_and(|s| !s.trim().is_empty());
        if stdio == http {
            return Err("MCP server needs exactly one nonempty command or url".into());
        }
        if stdio {
            if self.kind.as_deref().is_some_and(|k| k != "stdio")
                || self.url.is_some()
                || !self.headers.is_empty()
                || self.headers_helper.is_some()
                || self.oauth.is_some()
            {
                return Err("stdio MCP server cannot contain HTTP fields".into());
            }
        } else if self.kind.as_deref().is_some_and(|k| k != "http")
            || self.command.is_some()
            || !self.args.is_empty()
            || !self.env.is_empty()
            || self.cwd.is_some()
        {
            return Err("HTTP MCP server cannot contain stdio fields".into());
        }
        // Never echo rejected values: collection errors are displayed by both hosts.
        if self.headers.values().any(|v| !reference(v))
            || self.env.iter().any(|(k, v)| sensitive(k) && !reference(v))
            || self
                .url
                .as_ref()
                .is_some_and(|url| url.contains('@') || url.contains('?'))
        {
            return Err("MCP credentials must use environment references, headersHelper or OAuth; literal headers and URL credentials are not allowed".into());
        }
        Ok(())
    }
}

fn reference(value: &str) -> bool {
    let value = value.strip_prefix("Bearer ").unwrap_or(value);
    value
        .strip_prefix("${")
        .and_then(|v| v.strip_suffix('}'))
        .map(|v| v.strip_prefix("env:").unwrap_or(v))
        .is_some_and(|v| !v.is_empty() && v.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'))
}
fn sensitive(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    [
        "key",
        "token",
        "secret",
        "password",
        "credential",
        "authorization",
    ]
    .iter()
    .any(|part| name.contains(part))
}

pub type Servers = BTreeMap<String, Option<ServerDeclaration>>;

/// Preserve ordinary namespace patching but replace each named server whole.
pub fn patched(current: &serde_json::Value, patch: &serde_json::Value) -> serde_json::Value {
    let mut result = super::config::patched(current, patch);
    if let Some(entries) = patch.get("servers").and_then(serde_json::Value::as_object) {
        for (name, entry) in entries {
            result["servers"][name] = entry.clone();
        }
    }
    result
}
