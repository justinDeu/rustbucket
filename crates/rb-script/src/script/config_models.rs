//! Daemon-global model/transport patches. Session VMs validate but cannot
//! mutate daemon settings. Replay onto the pre-Lua baseline on every reload.
use super::LuaHost;
use crate::config::Settings;
use anyhow::{Result, bail};
use rb_lua::config::CollectedConfig;
use rb_schema::config::{ConfigAuthority, ModelOptions, patch_typed, patched};
use serde_json::Value;

#[derive(Clone, Default)]
pub struct ModelPatches {
    models: Value,
    transport: Value,
}

impl LuaHost {
    pub(super) fn stage_model_options(&self, config: &CollectedConfig) -> Result<()> {
        let mut options = self.model_patches();
        for patch in &config.patches {
            let target = match patch.path.as_str() {
                "models" => &mut options.models,
                "transport" => &mut options.transport,
                _ => continue,
            };
            if patch.origin.authority != ConfigAuthority::User {
                bail!(
                    "{} is daemon-global and requires user authority",
                    patch.path
                );
            }
            *target = patched(target, &patch.value);
        }
        if options.models.is_object() {
            // Use only accepted user patches. The live option tree can also
            // contain a project patch rejected at the authority check above.
            self.lua.set_app_data(patch_typed(
                &rb_lua::config_models::defaults(),
                &options.models,
            )?);
        }
        self.lua.set_app_data(options);
        Ok(())
    }

    pub fn model_options(&self) -> ModelOptions {
        self.lua
            .app_data_ref::<ModelOptions>()
            .map(|options| options.clone())
            .unwrap_or_else(rb_lua::config_models::defaults)
    }

    pub fn model_patches(&self) -> ModelPatches {
        self.lua
            .app_data_ref::<ModelPatches>()
            .map(|p| p.clone())
            .unwrap_or_default()
    }
}

impl ModelPatches {
    pub fn selection(&self, key: &str, fallback: Option<String>) -> Option<String> {
        match self.models.get(key) {
            Some(value) => value.as_str().map(str::to_owned),
            None => fallback,
        }
    }

    pub fn restore_baseline(&self, settings: &mut Settings, baseline: &Settings) {
        settings.provider = baseline.provider.clone();
        settings.max_retries = baseline.max_retries;
        settings.max_retry_delay_secs = baseline.max_retry_delay_secs;
        settings.stream_idle_timeout_secs = baseline.stream_idle_timeout_secs;
        settings.max_output_tokens = baseline.max_output_tokens;
        settings.reasoning_effort = baseline.reasoning_effort;
        settings.models_path_override = baseline.models_path_override.clone();
        settings.models_url = baseline.models_url.clone();
        settings.models_fetch_enabled = baseline.models_fetch_enabled;
    }

    pub fn apply(&self, settings: &mut Settings) {
        // A transport variable that does not parse does not win.
        let transport = rb_providers::TransportLimits::from_env();
        self.apply_with(settings, |name| match name {
            "RUSTBUCKET_MAX_RETRY_DELAY_SECS" => transport.max_retry_delay_secs.is_some(),
            "RUSTBUCKET_MAX_RETRIES" => transport.max_retries.is_some(),
            "RUSTBUCKET_STREAM_IDLE_TIMEOUT_SECS" => transport.stream_idle_timeout_secs.is_some(),
            _ => std::env::var_os(name).is_some(),
        });
    }

    /// [`Self::apply`] with `is_set` answering whether an environment
    /// variable is set, so a test need not change the process environment.
    pub(crate) fn apply_with(&self, settings: &mut Settings, is_set: impl Fn(&str) -> bool) {
        // The composition root already resolved environment/CLI settings. Do
        // not replace them with Lua when an environment override is present.
        macro_rules! field {
            ($object:expr, $key:literal, $field:ident, $env:literal) => {
                if !is_set($env) {
                    if let Some(value) = $object.get($key) {
                        settings.$field =
                            serde_json::from_value(value.clone()).expect("validated config field");
                    }
                }
            };
        }
        field!(
            self.transport,
            "max_retries",
            max_retries,
            "RUSTBUCKET_MAX_RETRIES"
        );
        field!(
            self.transport,
            "max_retry_delay_secs",
            max_retry_delay_secs,
            "RUSTBUCKET_MAX_RETRY_DELAY_SECS"
        );
        field!(
            self.transport,
            "stream_idle_timeout_secs",
            stream_idle_timeout_secs,
            "RUSTBUCKET_STREAM_IDLE_TIMEOUT_SECS"
        );
        field!(
            self.models,
            "max_output_tokens",
            max_output_tokens,
            "RUSTBUCKET_MAX_OUTPUT_TOKENS"
        );
        if !is_set("RUSTBUCKET_REASONING_EFFORT")
            && let Some(value) = self.models.get("reasoning_effort").and_then(Value::as_str)
        {
            settings.reasoning_effort =
                rb_schema::model::ReasoningEffort::parse(value).expect("validated effort");
        }
        if !super::provider_load::explicit_model_selection()
            && let Some(value) = self.models.get("provider").and_then(Value::as_str)
        {
            settings.provider = crate::config::providers::ProviderId::from_name(value);
        }
        if let Some(registry) = self.models.get("registry") {
            field!(
                registry,
                "path",
                models_path_override,
                "RUSTBUCKET_MODELS_PATH"
            );
            field!(registry, "url", models_url, "RUSTBUCKET_MODELS_URL");
            field!(
                registry,
                "fetch",
                models_fetch_enabled,
                "RUSTBUCKET_DISABLE_MODELS_FETCH"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn retry_wait_override_respects_the_environment_and_reloads() {
        let mut lua = patches();
        lua.transport = json!({"max_retry_delay_secs":15});
        let baseline = Settings {
            max_retry_delay_secs: Some(6),
            ..Settings::default()
        };
        let mut settings = baseline.clone();
        lua.apply_with(&mut settings, |var| {
            var == "RUSTBUCKET_MAX_RETRY_DELAY_SECS"
        });
        assert_eq!(
            settings.http_options().retry_policy().delay_cap,
            Some(std::time::Duration::from_secs(6))
        );
        lua.apply_with(&mut settings, |_| false);
        assert_eq!(
            settings.http_options().retry_policy().delay_cap,
            Some(std::time::Duration::from_secs(15))
        );
        lua.restore_baseline(&mut settings, &baseline);
        assert_eq!(settings.max_retry_delay_secs, Some(6));
    }

    fn patches() -> ModelPatches {
        ModelPatches {
            models: json!({"registry": {
                "path": "/lua/models.json",
                "url": "https://lua.example/api.json",
                "fetch": false,
            }}),
            transport: Value::Null,
        }
    }

    #[test]
    fn registry_options_set_the_registry_source_when_the_environment_says_nothing() {
        let mut settings = Settings::default();
        patches().apply_with(&mut settings, |_| false);
        assert_eq!(
            settings.models_path_override,
            Some("/lua/models.json".into())
        );
        assert_eq!(
            settings.models_url.as_deref(),
            Some("https://lua.example/api.json")
        );
        assert!(!settings.models_fetch_enabled);
    }

    #[test]
    fn the_environment_beats_the_registry_options_one_by_one() {
        let mut settings = Settings {
            models_path_override: Some("/env/models.json".into()),
            models_url: None,
            models_fetch_enabled: true,
            ..Settings::default()
        };
        patches().apply_with(&mut settings, |name| {
            name == "RUSTBUCKET_MODELS_PATH" || name == "RUSTBUCKET_DISABLE_MODELS_FETCH"
        });
        // The path and the fetch switch came from the environment and stay.
        assert_eq!(
            settings.models_path_override,
            Some("/env/models.json".into())
        );
        assert!(settings.models_fetch_enabled);
        // The URL had no environment variable, so Lua sets it.
        assert_eq!(
            settings.models_url.as_deref(),
            Some("https://lua.example/api.json")
        );
    }
}
