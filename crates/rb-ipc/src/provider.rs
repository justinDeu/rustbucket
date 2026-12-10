//! Provider DTOs: the provider list, auth status and registration choice.

use serde::{Deserialize, Serialize};

/// Source annotation on ModelList events.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ModelListSource {
    /// Models were fetched live from the provider's /v1/models endpoint.
    Cached,
    /// Models fell back to the configured (hardcoded) list.
    #[default]
    Configured,
}

/// What the model catalog knows of one model, for a client that lists models:
/// the window, the price and what it can do. Every figure is optional: the
/// catalog states what it holds and nothing else.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct ModelDetail {
    /// Context window in tokens.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u32>,
    /// Input price in USD per million tokens.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_per_mtok: Option<f64>,
    /// Output price in USD per million tokens.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_per_mtok: Option<f64>,
    /// The model reasons before it answers.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub reasoning: bool,
    /// The model reads images.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub vision: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProviderInfo {
    pub name: String,
    pub description: String,
    /// Provider kind: "openai-compat" | "openai-codex" | "anthropic".
    /// Defaulted for wire-compat with daemons that predate the field.
    #[serde(default)]
    pub kind: String,
    /// Registration source: "catalog" (unregistered) | "lua" | "app".
    /// Defaulted for wire-compat with daemons that predate the field.
    #[serde(default)]
    pub source: String,
    /// The catalog's env-var name for this provider's key, if it is an env-key
    /// provider. Only the *name* (never a value) — used by the picker's
    /// registration walk to offer "use $VAR" alongside pasting a key.
    #[serde(default)]
    pub register_env_var: Option<String>,
    /// Auth status for this provider (env-key presence or OAuth login state).
    #[serde(default)]
    pub auth: ProviderAuthStatus,
}

/// How a provider authenticates, and whether it currently has credentials.
/// Surfaced in the `/providers` picker so the user can see, per provider,
/// whether they can switch to it right now.
/// Endpoint-verification outcome for a provider whose API key is set.
///
/// For openai-compat providers the daemon probes `/v1/models` (reusing the
/// model-refresh path) and records whether the endpoint accepted the key.
/// Two providers can share one env var but target different endpoints (e.g.
/// zai vs zai-coding), so key *presence* alone does not mean the key works
/// for that provider's plan — this dimension captures the difference.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum KeyCheck {
    /// Provider is not endpoint-verifiable (e.g. not openai-compat), or the
    /// key is missing. A set key is taken at face value.
    #[default]
    NotApplicable,
    /// Key is set but the endpoint has not been probed yet, or only
    /// inconclusive (network/timeout) errors occurred.
    Unverified,
    /// The provider endpoint accepted the key.
    Verified,
    /// The provider endpoint rejected the key (401/403).
    Rejected,
}

/// The auth method the user picked when registering a provider in-app.
///
/// `Debug` is hand-written to redact the pasted key: the daemon logs every
/// parsed `ClientRequest` via `Debug`, so a derived impl would print the secret
/// verbatim to the log before any redaction-aware handler runs.
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "method", rename_all = "snake_case")]
pub enum RegisterAuthChoice {
    /// Use the catalog's env var for this provider's key.
    Env,
    /// Store this pasted key per-provider in the credential store.
    Stored { key: String },
    /// OAuth flow (the client triggers `ProviderLogin` next).
    OAuth,
}

impl std::fmt::Debug for RegisterAuthChoice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RegisterAuthChoice::Env => f.write_str("Env"),
            // Never print the pasted key — only that one is present.
            RegisterAuthChoice::Stored { .. } => f
                .debug_struct("Stored")
                .field("key", &"<redacted>")
                .finish(),
            RegisterAuthChoice::OAuth => f.write_str("OAuth"),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ProviderAuthStatus {
    /// API key supplied via an environment variable. `present` is whether
    /// that variable is currently set; `check` is the endpoint-verification
    /// outcome (only meaningful for openai-compat providers with the key set).
    EnvKey {
        var: String,
        present: bool,
        #[serde(default)]
        check: KeyCheck,
    },
    /// OAuth-based provider (openai-chatgpt): `logged_in` is whether a token
    /// is stored. `stale` means its access token has expired and should be
    /// replaced or refreshed before use.
    #[serde(rename = "oauth")]
    OAuth {
        logged_in: bool,
        #[serde(default, skip_serializing_if = "is_false")]
        stale: bool,
    },
    /// Per-provider API key pasted at in-app registration and kept in the
    /// program-managed credential store. `present` is whether a key is stored;
    /// `check` is the endpoint-verification outcome. The key is never surfaced.
    StoredKey {
        present: bool,
        #[serde(default)]
        check: KeyCheck,
    },
    /// Catalog entry the user has not registered (issue #82). Carries the exact
    /// one-line Lua to register it, shown (display-only) in the picker. Such
    /// providers are never probed or env-sniffed and cannot be switched to.
    NotRegistered { register_hint: String },
    /// No authentication configured for this provider.
    #[default]
    NoAuth,
}

fn is_false(value: &bool) -> bool {
    !*value
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::request::ClientRequest;

    #[test]
    fn register_auth_choice_debug_redacts_pasted_key() {
        // The daemon logs every parsed ClientRequest via Debug, so the pasted
        // key must never appear in the Debug output (issue #82/#83).
        let choice = RegisterAuthChoice::Stored {
            key: "sk-super-secret".to_string(),
        };
        let dbg = format!("{choice:?}");
        assert!(
            !dbg.contains("sk-super-secret"),
            "key leaked in Debug: {dbg}"
        );
        assert!(
            dbg.contains("<redacted>"),
            "Debug should mark redaction: {dbg}"
        );

        // And redacted transitively inside a ClientRequest (the real log site).
        let req = ClientRequest::RegisterProvider {
            session_id: "s".into(),
            provider: "zai".into(),
            auth: RegisterAuthChoice::Stored {
                key: "sk-super-secret".into(),
            },
        };
        assert!(
            !format!("{req:?}").contains("sk-super-secret"),
            "key leaked via ClientRequest Debug"
        );
    }
}
