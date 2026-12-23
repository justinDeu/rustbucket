//! Provider configuration: the provider types, the built-in catalog and the
//! merge of program-managed registrations.
//!
//! The built-in providers are *catalog* entries: known endpoints and auth
//! hints that are NOT usable until the user explicitly registers them, the
//! consent moment (issue #82). The catalog is data ([`builtin_catalog`]), so
//! resolving it needs no Lua VM. The `rb.providers` binding registers it and
//! takes the user's registrations and declarations on top.
//!
//! The authoritative model lists + context windows stay program-managed data
//! (bucket 2) — fetched at runtime into the data dir, never hand-maintained.
//! The static `models` list here is only an optional menu hint.

use anyhow::{Result, anyhow};
use serde::{Deserialize, Serialize};

/// Identifier of the *configured default* provider (the one resolved at
/// startup from `AppConfig::provider`).
///
/// The built-in provider names are modelled as explicit variants; any other
/// registered provider (users may add their own through `rb.providers`) falls
/// into [`ProviderId::Custom`]. Validation happens at the boundary
/// (config/env load), so downstream code carries a parsed value instead of a
/// bare string. The canonical wire/string form is preserved exactly via
/// [`ProviderId::as_str`] so persisted/registry names stay byte-identical.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProviderId {
    Anthropic,
    OpenAiChatGpt,
    Zai,
    ZaiCoding,
    Custom(String),
}

impl ProviderId {
    /// Parse a provider name string into a [`ProviderId`]. Unknown names map
    /// to [`ProviderId::Custom`] so user-registered providers round-trip.
    pub fn from_name(s: &str) -> Self {
        match s {
            "anthropic" => Self::Anthropic,
            "openai-chatgpt" => Self::OpenAiChatGpt,
            "zai" => Self::Zai,
            "zai-coding" => Self::ZaiCoding,
            other => Self::Custom(other.to_string()),
        }
    }

    /// Canonical registry/wire name for this provider. Byte-identical to the
    /// pre-refactor string form.
    pub fn as_str(&self) -> &str {
        match self {
            Self::Anthropic => "anthropic",
            Self::OpenAiChatGpt => "openai-chatgpt",
            Self::Zai => "zai",
            Self::ZaiCoding => "zai-coding",
            Self::Custom(name) => name,
        }
    }
}

impl std::fmt::Display for ProviderId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl From<&str> for ProviderId {
    fn from(s: &str) -> Self {
        Self::from_name(s)
    }
}

impl From<String> for ProviderId {
    fn from(s: String) -> Self {
        Self::from_name(&s)
    }
}

/// How a provider charges. A flat plan has no dollar cost per session, so a
/// status line has no cost to show for it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProviderBilling {
    #[default]
    PerToken,
    Subscription,
}

impl ProviderBilling {
    pub fn parse(s: &str) -> Result<Self> {
        match s {
            "per-token" => Ok(Self::PerToken),
            "subscription" => Ok(Self::Subscription),
            other => Err(anyhow!(
                "unknown `billing` {other:?}: use \"per-token\" or \"subscription\""
            )),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::PerToken => "per-token",
            Self::Subscription => "subscription",
        }
    }
}

/// The key of the [`ProviderFactory`](crate::kinds::ProviderFactory) that
/// builds a provider entry's driver. The three built-in drivers register as
/// `openai-compat`, `openai-codex` and `anthropic`. A host or plugin adds a
/// kind by registering a factory under a new key, and an entry names it here.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Deserialize, Serialize)]
#[serde(transparent)]
pub struct ProviderKind(std::borrow::Cow<'static, str>);

impl ProviderKind {
    pub const OPENAI_COMPAT_KEY: &'static str = "openai-compat";
    pub const OPENAI_CODEX_KEY: &'static str = "openai-codex";
    pub const ANTHROPIC_KEY: &'static str = "anthropic";

    pub const OPENAI_COMPAT: ProviderKind = ProviderKind::from_static(Self::OPENAI_COMPAT_KEY);
    pub const OPENAI_CODEX: ProviderKind = ProviderKind::from_static(Self::OPENAI_CODEX_KEY);
    pub const ANTHROPIC: ProviderKind = ProviderKind::from_static(Self::ANTHROPIC_KEY);

    pub const fn from_static(key: &'static str) -> Self {
        Self(std::borrow::Cow::Borrowed(key))
    }

    /// Parse a `kind` string from Lua. Any lowercase key of letters, digits
    /// and dashes is well formed. Whether a factory is registered under it
    /// is decided when the provider is built.
    pub fn parse(s: &str) -> Result<Self> {
        let well_formed = !s.is_empty()
            && !s.starts_with('-')
            && s.bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
        if well_formed {
            Ok(Self(std::borrow::Cow::Owned(s.to_string())))
        } else {
            Err(anyhow!(
                "invalid provider kind {s:?}: use lowercase letters, digits and dashes \
                 (built in: openai-compat, openai-codex, anthropic)"
            ))
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for ProviderKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// How a provider authenticates. Replaces the former bare `api_key_env`
/// string with a typed method so registration can carry OAuth and
/// user-function auth alongside env keys.
///
/// The catalog (built-in) entries declare their *supported* method as a hint;
/// registration may keep that default or override it (e.g. swap an env key for
/// a `pass`/`op` lookup function).
#[derive(Clone, Deserialize, Serialize, Default)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AuthMethod {
    /// API key read from a named environment variable.
    Env { var: String },
    /// OAuth flow; credentials live in the data dir (`secrets.json`), never here.
    OAuth,
    /// Key produced by a user-supplied function, called when a key is needed
    /// and again after the endpoint rejected the last one. Nothing is
    /// evaluated when the provider is declared. The function is held in
    /// memory only: it is skipped from serialization, and the key it returns
    /// never enters the entry.
    Function {
        #[serde(skip)]
        call: Option<KeyFunction>,
    },
    /// Per-provider key pasted at in-app registration and kept in the
    /// program-managed credential store (`secrets.json`). Hydrated into
    /// `resolved` when the provider list is materialized; the key is held in
    /// memory only, skipped from serialization, and redacted from `Debug`.
    Stored {
        #[serde(skip)]
        resolved: Option<String>,
    },
    /// Key printed by a helper command (a password manager, a vault
    /// client). The command runs when a key is needed and again after the
    /// key has been cached for `cache_secs` or the endpoint rejected it.
    Command { argv: Vec<String>, cache_secs: u64 },
    /// No authentication configured (e.g. a local endpoint, or a gateway
    /// that attaches the credential itself).
    #[default]
    None,
}

/// A function that returns an API key, or says why it cannot. It may block
/// and may be slow, so a caller runs it off the async runtime and under a
/// time budget. Clones share the function.
#[derive(Clone)]
pub struct KeyFunction(std::sync::Arc<dyn Fn() -> Result<String, String> + Send + Sync>);

impl KeyFunction {
    pub fn new(call: impl Fn() -> Result<String, String> + Send + Sync + 'static) -> Self {
        Self(std::sync::Arc::new(call))
    }

    pub fn call(&self) -> Result<String, String> {
        (self.0)()
    }

    /// Stands for the function: equal for clones, different for two
    /// functions. Lets a cache tell whether an entry still has the function
    /// a source was built for.
    pub fn id(&self) -> usize {
        std::sync::Arc::as_ptr(&self.0) as *const () as usize
    }
}

impl std::fmt::Debug for KeyFunction {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("KeyFunction")
    }
}

/// How long a helper command's output is reused unless the entry says so.
pub const DEFAULT_COMMAND_CACHE_SECS: u64 = 300;

impl std::fmt::Debug for AuthMethod {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AuthMethod::Env { var } => f.debug_struct("Env").field("var", var).finish(),
            AuthMethod::OAuth => f.write_str("OAuth"),
            // Never print the resolved secret — only whether one is present.
            AuthMethod::Function { call } => f
                .debug_struct("Function")
                .field("call", &call.as_ref().map(|_| "<function>"))
                .finish(),
            AuthMethod::Stored { resolved } => f
                .debug_struct("Stored")
                .field("resolved", &resolved.as_ref().map(|_| "<redacted>"))
                .finish(),
            // The argv names a program and its arguments, never the key.
            AuthMethod::Command { argv, cache_secs } => f
                .debug_struct("Command")
                .field("argv", argv)
                .field("cache_secs", cache_secs)
                .finish(),
            AuthMethod::None => f.write_str("None"),
        }
    }
}

impl AuthMethod {
    /// Convenience constructor for an env-var auth method.
    pub fn env(var: impl Into<String>) -> Self {
        AuthMethod::Env { var: var.into() }
    }
}

/// Where a provider's registration came from — shown in the `/providers`
/// picker so the user can tell a Lua-declared registration from an in-app one.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderSource {
    /// Unregistered catalog entry (built-in default, no consent yet).
    #[default]
    Catalog,
    /// Registered from user Lua (`rb.providers.register`/`add`/`setup`).
    Lua,
    /// Registered in-app via the `/providers` picker (persisted in data_dir).
    App,
}

impl ProviderSource {
    /// Stable wire string for the IPC `ProviderInfo.source` field.
    pub fn as_str(&self) -> &'static str {
        match self {
            ProviderSource::Catalog => "catalog",
            ProviderSource::Lua => "lua",
            ProviderSource::App => "app",
        }
    }
}

/// An allow-list applied to registry-derived model ids when unioning them into
/// a provider's `/model` listing.
///
/// models.dev cannot express provider-plan constraints (e.g. "served on a
/// ChatGPT subscription"), so a catalog entry may pin a prefix/suffix rule that
/// keeps only the slugs its backend actually accepts. A registry id passes when
/// it matches *any* configured prefix or suffix. This only ever narrows the
/// registry extras; a provider's Lua-configured `models` hint is authoritative
/// and never gated by this filter (issue #85).
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
pub struct RegistryFilter {
    /// Keep a registry id when it starts with one of these (e.g. `codex-`).
    #[serde(default)]
    pub prefixes: Vec<String>,
    /// Keep a registry id when it ends with one of these (e.g. `-sol`).
    #[serde(default)]
    pub suffixes: Vec<String>,
    /// Keep a registry id when it contains one of these anywhere (e.g. the
    /// `-codex-` marker of the `gpt-5.x-codex-spark` family, which no
    /// prefix/suffix rule can express).
    #[serde(default)]
    pub substrings: Vec<String>,
}

impl RegistryFilter {
    /// Whether `id` is allowed through the filter. A filter with no rules
    /// admits nothing (an empty allow-list is empty); callers hold the filter
    /// as `Option` and skip it entirely when absent.
    pub fn allows(&self, id: &str) -> bool {
        self.prefixes.iter().any(|p| id.starts_with(p.as_str()))
            || self.suffixes.iter().any(|s| id.ends_with(s.as_str()))
            || self.substrings.iter().any(|s| id.contains(s.as_str()))
    }

    /// True when no rules are configured (parsed from an empty Lua table).
    pub fn is_empty(&self) -> bool {
        self.prefixes.is_empty() && self.suffixes.is_empty() && self.substrings.is_empty()
    }
}

/// Client TLS of a provider entry, as file paths: absolute or `~/...`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
pub struct ProviderTls {
    /// PEM certificate presented to an endpoint that requires mutual TLS,
    /// with its chain after it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_cert: Option<String>,
    /// Unencrypted PKCS#8 PEM key of `client_cert` (`BEGIN PRIVATE KEY`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_key: Option<String>,
    /// PEM CA certificates trusted beside the system's, for an endpoint
    /// whose certificate a private CA signed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ca_cert: Option<String>,
}

impl ProviderTls {
    pub fn is_empty(&self) -> bool {
        self == &Self::default()
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ProviderConfig {
    pub name: String,
    pub kind: ProviderKind,
    /// Base URL of the API. Required for openai-compat. Optional for
    /// anthropic and openai-codex, which default to the vendor's endpoint.
    #[serde(default)]
    pub base_url: Option<String>,
    /// How this provider authenticates.
    #[serde(default)]
    pub auth: AuthMethod,
    pub default_model: String,
    #[serde(default)]
    pub models: Vec<String>,
    /// Whether the user has explicitly registered this provider. This is the
    /// consent moment (issue #82): catalog entries default to `false` and are
    /// never probed, env-sniffed, listed in `/model`, or switchable until
    /// registered. Lua (`register`/`add`/`setup`) or in-app registration set it.
    #[serde(default)]
    pub registered: bool,
    /// Where the registration came from (catalog / Lua / app). Drives the
    /// picker's source badge and the Lua-wins merge precedence.
    #[serde(default)]
    pub source: ProviderSource,
    /// Optional allow-list narrowing which registry-derived model ids are
    /// unioned into this provider's `/model` listing. Set per catalog entry in
    /// Lua for backends whose plan constraints models.dev can't express (e.g.
    /// openai-chatgpt's codex-served families). `None` means no extra gating
    /// beyond the global capability filter (issue #85).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub registry_filter: Option<RegistryFilter>,
    /// Whether usage is billed per token or covered by a plan. Set per
    /// catalog entry in Lua with `billing = "subscription"`.
    #[serde(default)]
    pub billing: ProviderBilling,
    /// Headers added to every request this provider sends, such as the
    /// routing or tenant header of a gateway. They follow the driver's own
    /// headers and win over them.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub headers: std::collections::BTreeMap<String, String>,
    /// Where an OAuth provider's token endpoint lives, in place of the
    /// vendor's own, for a proxy or a test server. Refreshing a token
    /// goes there.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_base_url: Option<String>,
    /// What the user's Lua states about this provider's models: the last
    /// layer of the catalog (see [`crate::models::overrides`]). Held in
    /// memory only, because a function in it lives in the VM that declared
    /// it.
    #[serde(skip)]
    pub model_overrides: crate::models::overrides::ModelOverrides,
    /// Maximum simultaneous model requests across this provider's drivers.
    /// Absent or zero leaves requests unrestricted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_concurrent_requests: Option<usize>,
    /// Transport limits for every model of this provider, under the limits
    /// a model states and over the global ones.
    #[serde(default, skip_serializing_if = "crate::TransportLimits::is_empty")]
    pub transport: crate::TransportLimits,
    /// Client certificate and extra CA, for an endpoint behind mutual TLS.
    #[serde(default, skip_serializing_if = "ProviderTls::is_empty")]
    pub tls: ProviderTls,
    /// Settings only the entry's kind reads, as the entry's `options` table
    /// gave them: the `fake` kind's schedule. `Null` when the entry has none.
    #[serde(default, skip_serializing_if = "serde_json::Value::is_null")]
    pub options: serde_json::Value,
}

impl ProviderConfig {
    /// The env var name for env-key auth, or `None` for other methods. Kept as
    /// an accessor so call sites that only care about the env-var name don't
    /// need to match the whole [`AuthMethod`].
    pub fn api_key_env(&self) -> Option<&str> {
        match &self.auth {
            AuthMethod::Env { var } => Some(var.as_str()),
            _ => None,
        }
    }

    /// Description for the providers list.
    pub fn description(&self) -> String {
        format!("{} ({})", self.name, self.kind)
    }
}

/// Mutable, thread-safe registry of providers.
///
/// Backs the `rb.providers` Lua API. Merge semantics: inserting a config
/// whose `name` already exists **overrides** the existing entry; a new name
/// is appended. This mirrors the previous built-in + user-file merge.
#[derive(Clone, Debug, Default)]
pub struct ProviderRegistry {
    providers: Vec<ProviderConfig>,
}

impl ProviderRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Insert or override by name (override built-in by name; new names add).
    pub fn upsert(&mut self, cfg: ProviderConfig) {
        if let Some(pos) = self.providers.iter().position(|p| p.name == cfg.name) {
            tracing::debug!(name = %cfg.name, "provider overridden via rb.providers");
            self.providers[pos] = cfg;
        } else {
            tracing::debug!(name = %cfg.name, "provider added via rb.providers");
            self.providers.push(cfg);
        }
    }

    pub fn get(&self, name: &str) -> Option<&ProviderConfig> {
        self.providers.iter().find(|p| p.name == name)
    }

    /// All providers in registration order.
    pub fn all(&self) -> Vec<ProviderConfig> {
        self.providers.clone()
    }

    /// Registered provider names, in order.
    pub fn names(&self) -> Vec<String> {
        self.providers.iter().map(|p| p.name.clone()).collect()
    }
}

/// The built-in catalog: every bundled provider, unregistered. Pure
/// built-ins, no user `init.lua` overrides.
pub fn builtin_catalog() -> Vec<ProviderConfig> {
    serde_json::from_str(include_str!("catalog.json")).expect("catalog.json is a provider list")
}

/// Apply program-managed registrations onto a Lua-resolved provider `base`
/// (issue #82/#83). For each catalog entry the user registered in-app, mark it
/// registered with the chosen auth method; a Lua-declared registration for the
/// same provider always wins (its entry stays `registered` with `source =
/// Lua`, untouched here). Stored-key auth — declared in Lua via
/// `rb.auth.stored()` or chosen in-app — is hydrated from `creds` so the built
/// providers carry the resolved key (keyed by provider identity, never shared).
pub fn apply_registrations(
    mut base: Vec<ProviderConfig>,
    store: &crate::registration::RegistrationStore,
    creds: &crate::registration::CredentialStore,
) -> Vec<ProviderConfig> {
    use crate::registration::PersistedAuth;
    for cfg in base.iter_mut() {
        if !cfg.registered
            && let Some(record) = store.providers.get(&cfg.name)
        {
            cfg.registered = true;
            cfg.source = ProviderSource::App;
            cfg.auth = match &record.auth {
                PersistedAuth::Env { var } => AuthMethod::Env { var: var.clone() },
                PersistedAuth::OAuth => AuthMethod::OAuth,
                PersistedAuth::Stored => AuthMethod::Stored { resolved: None },
            };
        }
        // Hydrate stored-key auth (Lua- or app-declared) from the credential
        // store. Never logged; held in memory on the resolved field only.
        if let AuthMethod::Stored { resolved } = &mut cfg.auth {
            *resolved = creds.get(&cfg.name).map(str::to_string);
        }
    }
    base
}

/// The exact one-line Lua a user adds to `init.lua` to register `name`.
/// Surfaced (display-only) in the `/providers` picker for catalog entries and
/// in the actionable errors raised for unregistered providers.
pub fn register_hint(name: &str) -> String {
    format!("rb.providers.register({name:?})")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn built_in_providers_resolve_to_the_catalog_defaults() {
        let providers = builtin_catalog();
        let mut names: Vec<&str> = providers.iter().map(|p| p.name.as_str()).collect();
        names.sort_unstable();
        assert_eq!(
            names,
            [
                "anthropic",
                "openai-chatgpt",
                "openai-platform",
                "synthetic",
                "zai",
                "zai-coding"
            ]
        );

        for (name, url, key, model) in [
            (
                "openai-platform",
                "https://api.openai.com/v1",
                "OPENAI_API_KEY",
                "gpt-5.4-mini",
            ),
            (
                "synthetic",
                "https://api.synthetic.new/openai/v1",
                "SYNTHETIC_API_KEY",
                "hf:zai-org/GLM-4.7-Flash",
            ),
        ] {
            let entry = providers.iter().find(|p| p.name == name).unwrap();
            assert_eq!(entry.kind, ProviderKind::OPENAI_COMPAT);
            assert_eq!(entry.api_key_env(), Some(key));
            assert_eq!(entry.base_url.as_deref(), Some(url));
            assert_eq!(entry.default_model, model);
            assert!(entry.models.contains(&entry.default_model));
            assert_eq!(entry.billing, ProviderBilling::PerToken);
            assert!(!entry.registered);
        }

        let zai = providers.iter().find(|p| p.name == "zai").unwrap();
        assert_eq!(zai.kind, ProviderKind::OPENAI_COMPAT);
        assert_eq!(
            zai.base_url.as_deref(),
            Some("https://api.z.ai/api/paas/v4")
        );
        assert_eq!(zai.api_key_env(), Some("ZAI_API_KEY"));
        assert_eq!(zai.default_model, "glm-4.5-air");
        assert_eq!(
            zai.models,
            [
                "glm-5.1",
                "glm-5-turbo",
                "glm-5",
                "glm-4.7",
                "glm-4.7-flash",
                "glm-4.6",
                "glm-4.5",
                "glm-4.5-air",
                "glm-4.5-flash"
            ]
            .map(String::from)
        );

        let coding = providers.iter().find(|p| p.name == "zai-coding").unwrap();
        assert_eq!(coding.default_model, "glm-4.7");
        assert_eq!(
            coding.models,
            [
                "glm-5.3",
                "glm-5.1",
                "glm-5-turbo",
                "glm-4.7",
                "glm-4.5-air"
            ]
            .map(String::from)
        );

        let chatgpt = providers
            .iter()
            .find(|p| p.name == "openai-chatgpt")
            .unwrap();
        assert_eq!(chatgpt.kind, ProviderKind::OPENAI_CODEX);
        assert!(chatgpt.base_url.is_none(), "openai-codex has no base_url");
        assert!(
            chatgpt.api_key_env().is_none(),
            "openai-codex is OAuth-based"
        );
        assert_eq!(chatgpt.default_model, "gpt-6-astra");
        assert_eq!(
            chatgpt.models,
            [
                "gpt-6-astra",
                "gpt-6.1-sol",
                "gpt-6-sol",
                "gpt-6-luna",
                "gpt-5.6-sol",
                "gpt-5.6-terra",
                "gpt-5.6-luna",
                "gpt-5.5",
            ]
            .map(String::from)
        );

        let anthropic = providers.iter().find(|p| p.name == "anthropic").unwrap();
        assert_eq!(anthropic.kind, ProviderKind::ANTHROPIC);
        assert_eq!(
            anthropic.base_url.as_deref(),
            Some("https://api.anthropic.com")
        );
        assert_eq!(anthropic.api_key_env(), Some("ANTHROPIC_API_KEY"));
        assert_eq!(anthropic.default_model, "claude-sonnet-4-5");
        // The `models` list is only a static menu hint. The authoritative
        // model list + context windows are fetched at runtime into the data
        // dir (program-managed data), never hand-maintained here.
        assert_eq!(
            anthropic.models,
            [
                "claude-sonnet-4-5",
                "claude-opus-4-7",
                "claude-haiku-4-5-20251001"
            ]
            .map(String::from)
        );
    }

    #[test]
    fn registry_filter_allows_by_prefix_suffix_or_substring() {
        let f = RegistryFilter {
            prefixes: vec!["codex-".to_string()],
            suffixes: vec![
                "-sol".to_string(),
                "-luna".to_string(),
                "-terra".to_string(),
            ],
            substrings: vec!["-codex-".to_string()],
        };
        assert!(f.allows("codex-mini"));
        assert!(f.allows("gpt-5.6-sol"));
        assert!(f.allows("gpt-5.6-luna"));
        // The `-codex-` marker admits the codex-spark family.
        assert!(f.allows("gpt-5.3-codex-spark"));
        assert!(!f.allows("gpt-5.6"));
        // Bare `-codex` slugs are no longer served and must not pass.
        assert!(!f.allows("gpt-5.1-codex"));
        assert!(!f.allows("text-embedding-3-large"));
        // A filter with no rules admits nothing.
        assert!(!RegistryFilter::default().allows("anything"));
    }

    #[test]
    fn the_flat_plan_endpoints_declare_a_subscription() {
        let providers = builtin_catalog();
        let billing = |name: &str| providers.iter().find(|p| p.name == name).unwrap().billing;
        assert_eq!(billing("zai-coding"), ProviderBilling::Subscription);
        assert_eq!(billing("openai-chatgpt"), ProviderBilling::Subscription);
        assert_eq!(billing("zai"), ProviderBilling::PerToken);
        assert_eq!(billing("anthropic"), ProviderBilling::PerToken);
    }

    #[test]
    fn a_kind_is_a_plain_key_and_the_builtin_ones_keep_their_names() {
        assert_eq!(
            ProviderKind::parse("openai-compat").unwrap(),
            ProviderKind::OPENAI_COMPAT
        );
        assert_eq!(
            ProviderKind::parse("openai-codex").unwrap(),
            ProviderKind::OPENAI_CODEX
        );
        assert_eq!(
            ProviderKind::parse("anthropic").unwrap(),
            ProviderKind::ANTHROPIC
        );
        assert_eq!(
            ProviderKind::parse("my-vendor2").unwrap().to_string(),
            "my-vendor2"
        );
        for bad in ["", "-x", "My Vendor", "a_b", "a/b"] {
            assert!(ProviderKind::parse(bad).is_err(), "{bad:?}");
        }
        // The catalog file and the registration store carry the key as a
        // bare string.
        let json = serde_json::to_string(&ProviderKind::ANTHROPIC).unwrap();
        assert_eq!(json, "\"anthropic\"");
        let back: ProviderKind = serde_json::from_str("\"made-up\"").unwrap();
        assert_eq!(back.as_str(), "made-up");
    }
}
