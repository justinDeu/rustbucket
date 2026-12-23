//! The auth status the `/providers` picker shows for each provider.

use crate::config::providers::ProviderConfig;
use rb_ipc::{KeyCheck, ProviderAuthStatus};

/// Derive the auth status shown in the `/providers` picker for one provider.
///
/// - `env_present`: whether the provider's env-key variable is set in the
///   current environment.
/// - `oauth_status`: whether the OpenAI OAuth record is missing, stale, or
///   current (only consulted for OAuth-based providers).
///
/// An unregistered catalog entry short-circuits to
/// [`ProviderAuthStatus::NotRegistered`] carrying the exact register() line —
/// it is never env-sniffed or endpoint-probed (issue #82). For registered
/// providers: env-key auth yields [`ProviderAuthStatus::EnvKey`], an OAuth
/// method (or OpenAI Codex kind) yields [`ProviderAuthStatus::OAuth`], anything
/// else has no configured auth.
///
/// `key_check` carries the endpoint-verification outcome for env-key
/// providers; callers pass [`KeyCheck::NotApplicable`] for providers that are
/// not endpoint-verifiable or whose key is missing.
pub fn derive_auth_status(
    cfg: &ProviderConfig,
    env_present: bool,
    oauth_status: rb_providers::auth::OpenAiLoginStatus,
    key_check: KeyCheck,
) -> ProviderAuthStatus {
    use crate::config::providers::{AuthMethod, ProviderKind};

    if !cfg.registered {
        return ProviderAuthStatus::NotRegistered {
            register_hint: crate::config::providers::register_hint(&cfg.name),
        };
    }

    match &cfg.auth {
        AuthMethod::Env { var } => ProviderAuthStatus::EnvKey {
            var: var.clone(),
            present: env_present,
            check: key_check,
        },
        AuthMethod::OAuth => ProviderAuthStatus::OAuth {
            logged_in: oauth_status != rb_providers::auth::OpenAiLoginStatus::Missing,
            stale: oauth_status == rb_providers::auth::OpenAiLoginStatus::Stale,
        },
        // A user function is not called here, as a helper command is not run:
        // "present" says init.lua gave the entry one.
        AuthMethod::Function { call } => ProviderAuthStatus::EnvKey {
            var: "<function>".to_string(),
            present: call.is_some(),
            check: key_check,
        },
        // A helper command resolves to a key the same way. It is not run
        // here, so "present" says it is configured.
        AuthMethod::Command { .. } => ProviderAuthStatus::EnvKey {
            var: "<command>".to_string(),
            present: env_present,
            check: key_check,
        },
        // A pasted per-provider stored key. Surfaced as a present/absent key
        // without ever exposing the value.
        AuthMethod::Stored { resolved } => ProviderAuthStatus::StoredKey {
            present: resolved.is_some(),
            check: key_check,
        },
        AuthMethod::None if cfg.kind == ProviderKind::OPENAI_CODEX => ProviderAuthStatus::OAuth {
            logged_in: oauth_status != rb_providers::auth::OpenAiLoginStatus::Missing,
            stale: oauth_status == rb_providers::auth::OpenAiLoginStatus::Stale,
        },
        AuthMethod::None => ProviderAuthStatus::NoAuth,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auth_status_reflects_env_and_oauth_state() {
        use crate::config::providers::{AuthMethod, ProviderKind};

        let env_provider = ProviderConfig {
            name: "zai".into(),
            kind: ProviderKind::OPENAI_COMPAT,
            base_url: Some("https://example.test".into()),
            auth: AuthMethod::env("ZAI_API_KEY"),
            default_model: "m".into(),
            models: vec![],
            registered: true,
            source: crate::config::providers::ProviderSource::Lua,
            registry_filter: None,
            billing: Default::default(),
            headers: Default::default(),
            auth_base_url: None,
            tls: Default::default(),
            options: Default::default(),
            max_concurrent_requests: None,
            model_overrides: Default::default(),
            transport: Default::default(),
        };
        // Missing key: present=false, verification not applicable.
        assert_eq!(
            derive_auth_status(
                &env_provider,
                false,
                rb_providers::auth::OpenAiLoginStatus::Current,
                KeyCheck::NotApplicable,
            ),
            ProviderAuthStatus::EnvKey {
                var: "ZAI_API_KEY".into(),
                present: false,
                check: KeyCheck::NotApplicable,
            }
        );
        // Key set but not yet probed → unverified.
        assert_eq!(
            derive_auth_status(
                &env_provider,
                true,
                rb_providers::auth::OpenAiLoginStatus::Missing,
                KeyCheck::Unverified,
            ),
            ProviderAuthStatus::EnvKey {
                var: "ZAI_API_KEY".into(),
                present: true,
                check: KeyCheck::Unverified,
            }
        );
        // Endpoint accepted the key → verified.
        assert_eq!(
            derive_auth_status(
                &env_provider,
                true,
                rb_providers::auth::OpenAiLoginStatus::Missing,
                KeyCheck::Verified,
            ),
            ProviderAuthStatus::EnvKey {
                var: "ZAI_API_KEY".into(),
                present: true,
                check: KeyCheck::Verified,
            }
        );
        // Endpoint rejected the key → rejected (distinct from missing).
        assert_eq!(
            derive_auth_status(
                &env_provider,
                true,
                rb_providers::auth::OpenAiLoginStatus::Missing,
                KeyCheck::Rejected,
            ),
            ProviderAuthStatus::EnvKey {
                var: "ZAI_API_KEY".into(),
                present: true,
                check: KeyCheck::Rejected,
            }
        );

        let oauth_provider = ProviderConfig {
            name: "openai-chatgpt".into(),
            kind: ProviderKind::OPENAI_CODEX,
            base_url: None,
            auth: AuthMethod::OAuth,
            default_model: "gpt".into(),
            models: vec![],
            registered: true,
            source: crate::config::providers::ProviderSource::Lua,
            registry_filter: None,
            billing: Default::default(),
            headers: Default::default(),
            auth_base_url: None,
            tls: Default::default(),
            options: Default::default(),
            max_concurrent_requests: None,
            model_overrides: Default::default(),
            transport: Default::default(),
        };
        // OAuth provider: env/check flags ignored, oauth flag drives the state.
        assert_eq!(
            derive_auth_status(
                &oauth_provider,
                false,
                rb_providers::auth::OpenAiLoginStatus::Current,
                KeyCheck::NotApplicable,
            ),
            ProviderAuthStatus::OAuth {
                logged_in: true,
                stale: false,
            }
        );
        assert_eq!(
            derive_auth_status(
                &oauth_provider,
                true,
                rb_providers::auth::OpenAiLoginStatus::Stale,
                KeyCheck::NotApplicable,
            ),
            ProviderAuthStatus::OAuth {
                logged_in: true,
                stale: true,
            }
        );
        assert_eq!(
            derive_auth_status(
                &oauth_provider,
                true,
                rb_providers::auth::OpenAiLoginStatus::Missing,
                KeyCheck::NotApplicable,
            ),
            ProviderAuthStatus::OAuth {
                logged_in: false,
                stale: false,
            }
        );

        let no_auth = ProviderConfig {
            name: "local".into(),
            kind: ProviderKind::OPENAI_COMPAT,
            base_url: Some("http://localhost:1234".into()),
            auth: AuthMethod::None,
            default_model: "m".into(),
            models: vec![],
            registered: true,
            source: crate::config::providers::ProviderSource::Lua,
            registry_filter: None,
            billing: Default::default(),
            headers: Default::default(),
            auth_base_url: None,
            tls: Default::default(),
            options: Default::default(),
            max_concurrent_requests: None,
            model_overrides: Default::default(),
            transport: Default::default(),
        };
        assert_eq!(
            derive_auth_status(
                &no_auth,
                false,
                rb_providers::auth::OpenAiLoginStatus::Missing,
                KeyCheck::NotApplicable,
            ),
            ProviderAuthStatus::NoAuth
        );

        // Unregistered catalog entry short-circuits to NotRegistered with the
        // exact register() line — never env-sniffed.
        let catalog = ProviderConfig {
            name: "zai-coding".into(),
            kind: ProviderKind::OPENAI_COMPAT,
            base_url: Some("https://example.test".into()),
            auth: AuthMethod::env("ZAI_API_KEY"),
            default_model: "m".into(),
            models: vec![],
            registered: false,
            source: crate::config::providers::ProviderSource::Catalog,
            registry_filter: None,
            billing: Default::default(),
            headers: Default::default(),
            auth_base_url: None,
            tls: Default::default(),
            options: Default::default(),
            max_concurrent_requests: None,
            model_overrides: Default::default(),
            transport: Default::default(),
        };
        assert_eq!(
            derive_auth_status(
                &catalog,
                true,
                rb_providers::auth::OpenAiLoginStatus::Current,
                KeyCheck::Verified,
            ),
            ProviderAuthStatus::NotRegistered {
                register_hint: r#"rb.providers.register("zai-coding")"#.into(),
            }
        );
    }
}
