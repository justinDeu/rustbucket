//! Types for the models.dev registry.
//!
//! The registry is the community-maintained catalogue served at
//! `https://models.dev/api.json`. Its top-level shape is a map from provider
//! id (e.g. `"anthropic"`, `"openai"`) to a provider description that carries
//! an npm driver hint, a canonical API base URL, the env vars that hold API
//! keys, and a map of models with their limits / pricing / capabilities.
//!
//! We parse that raw shape into [`RegistryPayload`] and then flatten it into a
//! cheap-to-query in-memory [`Registry`] whose per-model metadata is captured
//! by [`ModelInfo`]. Everything provider-facing that is *program-managed data*
//! (context windows, pricing, capability flags) lives here; the provider
//! *definitions* (driver kind, base URL, key env) come from Lua.

pub use rb_schema::usage::ModelPricing;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// The full registry payload from `models.dev/api.json`.
///
/// Top-level keys are provider IDs; each value describes a provider and all
/// of its models.
///
/// The payload is 5.7 MB, and the daemon parses it on every start. The types
/// hold only the fields [`ModelInfo`] reads, and the top-level map is
/// `transparent` rather than `flatten`: `flatten` buffers the whole document
/// into an untyped tree first, which tripled the parse time and left tens of
/// megabytes of freed heap behind.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(transparent)]
pub struct RegistryPayload {
    pub providers: HashMap<String, RegistryProvider>,
}

/// A single provider entry from the registry.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct RegistryProvider {
    /// NPM package that drives this provider (used to infer the driver kind).
    #[serde(default)]
    pub npm: Option<String>,
    /// Canonical API base URL, when the provider has one.
    #[serde(default)]
    pub api: Option<String>,
    /// Environment variables that hold API keys, most-preferred first.
    #[serde(default)]
    pub env: Vec<String>,
    /// Models offered by this provider, keyed by model ID.
    #[serde(default)]
    pub models: HashMap<String, RegistryModel>,
}

/// A single model entry from the registry.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct RegistryModel {
    /// Model ID (same as the map key).
    #[serde(default)]
    pub id: String,
    /// Human-readable name.
    #[serde(default)]
    pub name: String,
    /// Whether the model supports extended reasoning / thinking.
    #[serde(default)]
    pub reasoning: bool,
    /// Whether the model supports tool / function calling.
    #[serde(default)]
    pub tool_call: bool,
    /// Input / output modalities.
    #[serde(default)]
    pub modalities: Option<RegistryModalities>,
    /// Token limits.
    #[serde(default)]
    pub limit: Option<RegistryLimit>,
    /// Pricing (USD per million tokens).
    #[serde(default)]
    pub cost: Option<RegistryCost>,
}

/// Input / output modality lists.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct RegistryModalities {
    #[serde(default)]
    pub input: Vec<String>,
    #[serde(default)]
    pub output: Vec<String>,
}

/// Token limits for a model.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct RegistryLimit {
    /// Maximum context window (input + output).
    #[serde(default)]
    pub context: Option<u64>,
    /// Maximum output tokens.
    #[serde(default)]
    pub output: Option<u64>,
}

/// Pricing information (USD per million tokens).
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct RegistryCost {
    /// Input price per million tokens.
    #[serde(default)]
    pub input: Option<f64>,
    /// Output price per million tokens.
    #[serde(default)]
    pub output: Option<f64>,
    /// Price per million tokens read from the prompt cache.
    #[serde(default)]
    pub cache_read: Option<f64>,
    /// Price per million tokens written to the prompt cache.
    #[serde(default)]
    pub cache_write: Option<f64>,
}

/// Flattened, simplified per-model metadata used by the merge layer.
///
/// Extracted from a [`RegistryModel`] after parsing so downstream code never
/// has to reach through the nested `limit` / `cost` / `modalities` options.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ModelInfo {
    pub id: String,
    pub name: String,
    pub context_window: Option<u32>,
    pub max_output_tokens: Option<u32>,
    pub input_price_per_mtok: Option<f64>,
    pub output_price_per_mtok: Option<f64>,
    pub cache_read_price_per_mtok: Option<f64>,
    pub cache_write_price_per_mtok: Option<f64>,
    pub supports_tools: bool,
    pub supports_vision: bool,
    /// The registry lists the model's input modalities, so `supports_vision`
    /// is an answer and not a default.
    pub vision_known: bool,
    pub supports_reasoning: bool,
    /// Whether the model can emit text output. `false` for image / audio /
    /// embedding models whose registry `modalities.output` excludes `"text"`.
    /// Defaults to `true` when the registry omits modalities (can't tell, so
    /// don't exclude on this basis).
    pub supports_text_output: bool,
}

impl ModelInfo {
    /// Extract simplified model info from a raw registry model entry.
    pub fn from_registry(model: RegistryModel) -> Self {
        // A context of 0 is how the registry marks "not a chat model"
        // (e.g. image models); treat it as "unknown" rather than a real cap.
        let context_window = model
            .limit
            .as_ref()
            .and_then(|l| l.context)
            .filter(|&c| c > 0)
            .map(|v| v as u32);
        let max_output_tokens = model
            .limit
            .as_ref()
            .and_then(|l| l.output)
            .filter(|&o| o > 0)
            .map(|v| v as u32);
        let input_price = model.cost.as_ref().and_then(|c| c.input);
        let output_price = model.cost.as_ref().and_then(|c| c.output);
        let cache_read_price = model.cost.as_ref().and_then(|c| c.cache_read);
        let cache_write_price = model.cost.as_ref().and_then(|c| c.cache_write);
        let vision_known = model
            .modalities
            .as_ref()
            .is_some_and(|m| !m.input.is_empty());
        let supports_vision = model
            .modalities
            .as_ref()
            .map(|m| m.input.iter().any(|m| m == "image"))
            .unwrap_or(false);
        // A model is text-emitting unless the registry lists output modalities
        // that omit "text" (image/audio/embedding models). An absent or empty
        // output list is treated as "unknown → assume text" so a sparse
        // registry entry for a real chat model is not dropped.
        let supports_text_output = model
            .modalities
            .as_ref()
            .map(|m| m.output.is_empty() || m.output.iter().any(|o| o == "text"))
            .unwrap_or(true);

        Self {
            id: model.id,
            name: model.name,
            context_window,
            max_output_tokens,
            input_price_per_mtok: input_price,
            output_price_per_mtok: output_price,
            cache_read_price_per_mtok: cache_read_price,
            cache_write_price_per_mtok: cache_write_price,
            supports_tools: model.tool_call,
            supports_vision,
            vision_known,
            supports_reasoning: model.reasoning,
            supports_text_output,
        }
    }
}

/// In-memory, post-parse view of the registry: provider id -> provider info.
#[derive(Clone, Debug, Default)]
pub struct Registry {
    pub providers: HashMap<String, RegistryProviderInfo>,
}

/// Per-provider registry data (simplified).
#[derive(Clone, Debug, Default)]
pub struct RegistryProviderInfo {
    /// The npm string from the registry (used to infer the driver kind).
    pub npm: Option<String>,
    /// Canonical API base URL from the registry.
    pub api: Option<String>,
    /// Env var names for API keys, most-preferred first.
    pub env: Vec<String>,
    /// Model ID -> model metadata.
    pub models: HashMap<String, ModelInfo>,
    /// Model IDs sorted lexically for deterministic ordering (the raw JSON is
    /// an unordered object, so we impose a stable order here).
    pub model_ids: Vec<String>,
}

impl Registry {
    /// Parse from raw JSON bytes.
    pub fn from_json(data: &[u8]) -> anyhow::Result<Self> {
        let payload: RegistryPayload = serde_json::from_slice(data)?;
        Ok(Self::from_payload(payload))
    }

    /// Parse from a JSON string.
    pub fn from_json_str(data: &str) -> anyhow::Result<Self> {
        let payload: RegistryPayload = serde_json::from_str(data)?;
        Ok(Self::from_payload(payload))
    }

    fn from_payload(payload: RegistryPayload) -> Self {
        let mut providers = HashMap::with_capacity(payload.providers.len());
        for (provider_id, provider) in payload.providers {
            let mut models = HashMap::with_capacity(provider.models.len());
            let mut model_ids: Vec<String> = Vec::with_capacity(provider.models.len());
            for (model_id, model) in provider.models {
                // The registry's `id` field is sometimes empty in hand-written
                // fixtures; fall back to the map key so `ModelInfo.id` is set.
                let mut info = ModelInfo::from_registry(model);
                if info.id.is_empty() {
                    info.id = model_id.clone();
                }
                model_ids.push(model_id.clone());
                models.insert(model_id, info);
            }
            // JSON objects have no defined order; sort for determinism.
            model_ids.sort();
            providers.insert(
                provider_id,
                RegistryProviderInfo {
                    npm: provider.npm,
                    api: provider.api,
                    env: provider.env,
                    models,
                    model_ids,
                },
            );
        }
        Self { providers }
    }

    /// Get model info for a specific provider+model combination.
    pub fn get_model_info(&self, provider: &str, model: &str) -> Option<&ModelInfo> {
        self.providers.get(provider)?.models.get(model)
    }

    /// Get all model IDs for a provider (empty if the provider is unknown).
    pub fn models_for_provider(&self, provider: &str) -> Vec<String> {
        self.providers
            .get(provider)
            .map(|p| p.model_ids.clone())
            .unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_minimal_registry() {
        let json = r#"{
            "test-provider": {
                "id": "test-provider",
                "name": "Test Provider",
                "models": {
                    "test-model": {
                        "id": "test-model",
                        "name": "Test Model",
                        "tool_call": true,
                        "reasoning": true,
                        "modalities": { "input": ["text", "image"], "output": ["text"] },
                        "limit": { "context": 128000, "output": 4096 },
                        "cost": { "input": 0.5, "output": 1.5 }
                    }
                }
            }
        }"#;
        let registry = Registry::from_json_str(json).unwrap();
        let provider = registry.providers.get("test-provider").unwrap();
        assert_eq!(provider.model_ids, vec!["test-model"]);
        let model = provider.models.get("test-model").unwrap();
        assert_eq!(model.context_window, Some(128000));
        assert_eq!(model.max_output_tokens, Some(4096));
        assert_eq!(model.input_price_per_mtok, Some(0.5));
        assert_eq!(model.output_price_per_mtok, Some(1.5));
        assert!(model.supports_tools);
        assert!(model.supports_vision);
        assert!(model.supports_reasoning);
    }

    #[test]
    fn cache_prices_are_read_when_the_registry_lists_them() {
        let json = r#"{
            "p": { "models": {
                "cached": { "cost": { "input": 3, "output": 15, "cache_read": 0.3, "cache_write": 3.75 } },
                "plain": { "cost": { "input": 1, "output": 2 } }
            } }
        }"#;
        let registry = Registry::from_json_str(json).unwrap();
        let models = &registry.providers.get("p").unwrap().models;
        let cached = models.get("cached").unwrap();
        assert_eq!(cached.cache_read_price_per_mtok, Some(0.3));
        assert_eq!(cached.cache_write_price_per_mtok, Some(3.75));
        let plain = models.get("plain").unwrap();
        assert_eq!(plain.cache_read_price_per_mtok, None);
        assert_eq!(plain.cache_write_price_per_mtok, None);
    }

    #[test]
    fn zero_context_is_treated_as_unknown() {
        // Image-only models report a context of 0 in the registry.
        let json = r#"{
            "p": { "models": { "img": { "limit": { "context": 0, "output": 0 } } } }
        }"#;
        let registry = Registry::from_json_str(json).unwrap();
        let info = registry.get_model_info("p", "img").unwrap();
        assert_eq!(info.context_window, None);
        assert_eq!(info.max_output_tokens, None);
    }

    #[test]
    fn output_modalities_drive_text_output_flag() {
        // Chat model: output includes "text" → text-emitting.
        let json = r#"{
            "p": { "models": {
                "chat": { "tool_call": true,
                    "modalities": { "input": ["text"], "output": ["text"] } },
                "img": { "tool_call": false,
                    "modalities": { "input": ["text"], "output": ["image"] } },
                "embed": { "tool_call": false,
                    "modalities": { "input": ["text"], "output": ["embedding"] } },
                "sparse": { "tool_call": true }
            } }
        }"#;
        let registry = Registry::from_json_str(json).unwrap();
        assert!(
            registry
                .get_model_info("p", "chat")
                .unwrap()
                .supports_text_output
        );
        assert!(
            !registry
                .get_model_info("p", "img")
                .unwrap()
                .supports_text_output
        );
        assert!(
            !registry
                .get_model_info("p", "embed")
                .unwrap()
                .supports_text_output
        );
        // Modalities absent → assume text (don't drop a sparse chat entry).
        assert!(
            registry
                .get_model_info("p", "sparse")
                .unwrap()
                .supports_text_output
        );
    }

    #[test]
    fn missing_id_falls_back_to_map_key() {
        let json = r#"{ "p": { "models": { "m1": { "name": "M1" } } } }"#;
        let registry = Registry::from_json_str(json).unwrap();
        let info = registry.get_model_info("p", "m1").unwrap();
        assert_eq!(info.id, "m1");
    }

    #[test]
    fn model_ids_are_sorted_for_determinism() {
        let json = r#"{
            "p": { "models": {
                "m2": { "id": "m2" }, "m1": { "id": "m1" }, "m3": { "id": "m3" }
            } }
        }"#;
        let registry = Registry::from_json_str(json).unwrap();
        assert_eq!(registry.models_for_provider("p"), vec!["m1", "m2", "m3"]);
    }
}

#[cfg(test)]
mod parse_cost {
    use super::*;

    /// Parse cost of a real models.dev payload. Run by hand with
    /// `RB_REGISTRY_FILE=<registry.json> cargo test --release -p rb-providers
    /// parse_cost -- --ignored --nocapture`.
    #[test]
    #[ignore = "timing probe; needs RB_REGISTRY_FILE"]
    fn registry_parse_cost() {
        let path = std::env::var("RB_REGISTRY_FILE").expect("RB_REGISTRY_FILE");
        let data = std::fs::read(path).unwrap();
        for _ in 0..5 {
            let started = std::time::Instant::now();
            let registry = Registry::from_json(&data).unwrap();
            let models: usize = registry.providers.values().map(|p| p.models.len()).sum();
            eprintln!(
                "parse {} bytes: {:?}, {} providers, {models} models",
                data.len(),
                started.elapsed(),
                registry.providers.len()
            );
            let started = std::time::Instant::now();
            let catalog = super::super::merge::ModelCatalog::build(
                crate::config::builtin_catalog(),
                &registry,
                Default::default(),
            );
            let built = started.elapsed();
            let started = std::time::Instant::now();
            let small = catalog.resolve_small_model("zai", "glm-4.7");
            eprintln!(
                "build {built:?}, small model {:?} ({small:?})",
                started.elapsed()
            );
        }
    }
}
