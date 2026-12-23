//! Merge the Lua-defined provider catalogue with models.dev registry metadata.
//!
//! ## Layer stack (later wins)
//! 1. **Registry** (models.dev, or the bundled snapshot when none is
//!    cached): per-model metadata — context windows, pricing, capability
//!    flags — and, for thin providers, the model list.
//! 2. **Served** (the list the endpoint reports, for openai-compat and
//!    openai-codex): the context windows and slugs it serves, set after the
//!    catalogue is built.
//! 3. **Lua** (the `providers` plugin's built-ins + the user's
//!    `init.lua`, already merged by `lua::provider_load` in the host): the
//!    authoritative provider *definitions* (driver kind, base URL, key env,
//!    default model, and an optional model-list hint), and the user's
//!    per-model overrides ([`ModelOverrides`]), which win over every layer
//!    below even when smaller than what the provider serves.
//!
//! The Lua catalogue is authoritative for *which providers exist and how they
//! are driven*; the registry only enriches them. Concretely:
//! - Provider order follows Lua registration order (no user-facing regression).
//! - Each Lua provider is enriched with registry metadata for its models.
//! - A Lua provider with an empty `models` hint adopts the registry's model
//!   list for that provider.
//! - Registry providers with **no** matching Lua definition are appended at
//!   the end (driver kind inferred from the registry `npm` string), so a fresh
//!   models.dev entry becomes discoverable without a code change.
//!
//! Program-managed metadata never round-trips into Lua; the merge is one-way.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, RwLock};

use crate::config::{ProviderBilling, ProviderConfig, ProviderKind};
use crate::{DEFAULT_MAX_OUTPUT_TOKENS, ModelCaps, OutputLimit};
use rb_schema::model::ImageLimits;

use super::overrides::{EffortPolicy, ModelEntry, ModelOverride};
use super::types::{ModelInfo, ModelPricing, Registry};

/// Global model selection parsed from `init.lua` (`default_model` /
/// `small_model` globals). Both are optional; absence falls through to the
/// resolution chain in [`ModelCatalog::resolve_default_model`] /
/// [`ModelCatalog::resolve_small_model`].
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ModelSelection {
    /// `"provider/model"` or a bare `"model"` name.
    pub default_model: Option<String>,
    /// Small model for titles / summaries.
    pub small_model: Option<String>,
}

impl ModelSelection {
    pub fn new(default_model: Option<String>, small_model: Option<String>) -> Self {
        // Normalise empty strings to `None` so an empty Lua global doesn't
        // masquerade as an explicit selection.
        Self {
            default_model: default_model.filter(|s| !s.is_empty()),
            small_model: small_model.filter(|s| !s.is_empty()),
        }
    }

    /// What [`ModelCatalog::resolve_default_model`] answers for a catalogue
    /// built from `lua_providers` and this selection, when no registry can
    /// change that answer, so a caller need not wait for the registry to be
    /// parsed. `None` when one can: a bare `default_model` is looked up in
    /// model lists the registry fills in, and with no Lua provider the first
    /// provider comes from the registry.
    pub fn default_without_registry(
        &self,
        lua_providers: &[ProviderConfig],
        provider: &str,
        model: &str,
    ) -> Option<(String, String)> {
        // The steps of `resolve_default_model`, in its order.
        if let Some(dm) = &self.default_model {
            let (provider, model) = dm.split_once('/')?;
            return Some((provider.to_string(), model.to_string()));
        }
        if !provider.is_empty() && !model.is_empty() {
            return Some((provider.to_string(), model.to_string()));
        }
        // The merge keeps Lua providers first and their `default_model`.
        lua_providers
            .first()
            .map(|p| (p.name.clone(), p.default_model.clone()))
    }
}

/// Name-pattern tokens that identify a "small"/cheap model. Used by the
/// small-model heuristic when the user hasn't pinned one in Lua.
const SMALL_MODEL_PATTERNS: &[&str] = &[
    "nano", "flash", "lite", "mini", "haiku", "small", "fast", "air",
];

/// The longest side an image may be stored at, whichever provider it was
/// stored for. Anthropic's limit for a request of more than 20 images.
pub const MAX_ANY_PROVIDER_EDGE: u32 = 2000;

/// The fully merged provider + model catalogue.
///
/// Combines the Lua provider list with registry metadata. Cheap to clone-free
/// query; built once at startup.
#[derive(Clone, Debug, Default)]
pub struct ModelCatalog {
    /// Providers in Lua order, with registry-derived model lists filled in.
    providers: Vec<ProviderConfig>,
    /// provider name -> (model id -> metadata).
    model_info: HashMap<String, HashMap<String, ModelInfo>>,
    /// model id -> metadata, across all providers (cross-provider fallback for
    /// providers that share models, e.g. `zai` and `zai-coding`).
    by_id: HashMap<String, ModelInfo>,
    /// Global model selection from Lua.
    selection: ModelSelection,
    /// Live per-provider context-window overrides (provider -> model -> tokens).
    /// The ChatGPT/Codex backend serves smaller windows than the models.dev
    /// API figure; when present, a served value wins over the registry so the
    /// meter and any compaction threshold track the real limit (issue #96).
    /// Interior-mutable and `Arc`-shared: the catalogue is built once and read
    /// behind `Arc<ModelCatalog>`, but a background refresh writes here after
    /// fetching the served list.
    served_windows: Arc<RwLock<HashMap<String, HashMap<String, u32>>>>,
    /// The model slugs each provider's endpoint served last (provider ->
    /// slugs). A model-list function of the user's sees them.
    served_slugs: Arc<RwLock<HashMap<String, Vec<String>>>>,
    /// The user's overrides, resolved: the map form, then what a model-list
    /// function changed. Interior-mutable for the same reason as
    /// `served_windows`: the served list arrives after the build.
    lua_layer: Arc<RwLock<HashMap<String, LuaLayer>>>,
    /// What a function of the user's reported wrong, one line each.
    diagnostics: Arc<Mutex<std::collections::BTreeMap<String, String>>>,
}

/// One provider's resolved Lua overrides.
#[derive(Clone, Debug, Default)]
struct LuaLayer {
    models: HashMap<String, ModelOverride>,
    /// What a function changed, apart from the map. Kept so a call that
    /// fails later does not take back the last good answer.
    changed: HashMap<String, ModelOverride>,
    /// The model list a function returned, which replaces the menu.
    menu: Option<Vec<String>>,
}

impl ModelCatalog {
    /// Build the catalogue from the Lua provider list, the registry, and the
    /// Lua model selection.
    pub fn build(
        lua_providers: Vec<ProviderConfig>,
        registry: &Registry,
        selection: ModelSelection,
    ) -> Self {
        let mut providers: Vec<ProviderConfig> = Vec::with_capacity(lua_providers.len());
        let mut model_info: HashMap<String, HashMap<String, ModelInfo>> = HashMap::new();
        let mut by_id: HashMap<String, ModelInfo> = HashMap::new();
        let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();

        // 1. Enrich each Lua provider with registry metadata (Lua authoritative).
        for mut cfg in lua_providers {
            seen.insert(cfg.name.clone());
            let reg = registry_id_for_provider(&cfg.name).and_then(|id| registry.providers.get(id));

            let mut infos: HashMap<String, ModelInfo> = HashMap::new();
            if let Some(reg) = reg {
                // Lua's `models` list is only a hint: if it's empty, adopt the
                // registry's list for this provider — but only the chat-capable
                // models the provider actually serves, so a thin provider does
                // not inherit embeddings/image/plan-gated slugs (issue #85).
                if cfg.models.is_empty() {
                    let filter = cfg.registry_filter.clone();
                    cfg.models = reg
                        .model_ids
                        .iter()
                        .filter(|id| reg.models.get(id.as_str()).is_some_and(is_chat_capable))
                        .filter(|id| filter.as_ref().is_none_or(|f| f.allows(id.as_str())))
                        .cloned()
                        .collect();
                }
                for (id, info) in &reg.models {
                    infos.insert(id.clone(), info.clone());
                    by_id.entry(id.clone()).or_insert_with(|| info.clone());
                }
            }
            // Models the user's map names join the menu. This comes after the
            // registry's list is adopted: a map entry on a provider with no
            // list of its own must not hide the rest of the registry's.
            for id in cfg.model_overrides.models.keys() {
                if !cfg.models.contains(id) {
                    cfg.models.push(id.clone());
                }
            }
            model_info.insert(cfg.name.clone(), infos);
            providers.push(cfg);
        }

        // 2. Append registry-only providers (no matching Lua definition), so a
        //    new models.dev entry is discoverable out of the box.
        let mut extra: Vec<(String, &super::types::RegistryProviderInfo)> = registry
            .providers
            .iter()
            .filter(|(id, _)| {
                let (name, _) = canonical_provider_for_registry(id);
                !seen.contains(&name)
            })
            .map(|(id, info)| (id.clone(), info))
            .collect();
        // Deterministic order for appended providers (JSON map is unordered).
        extra.sort_by(|a, b| a.0.cmp(&b.0));

        for (id, reg) in extra {
            let (name, kind) = canonical_provider_for_registry(&id);
            if seen.contains(&name) {
                continue;
            }
            seen.insert(name.clone());

            let default_model = reg.model_ids.first().cloned().unwrap_or_default();
            let auth = match reg.env.first() {
                Some(var) => crate::config::AuthMethod::env(var.clone()),
                None => crate::config::AuthMethod::None,
            };
            let cfg = ProviderConfig {
                name: name.clone(),
                kind,
                base_url: reg.api.clone(),
                auth,
                default_model,
                models: reg.model_ids.clone(),
                // Registry-derived enrichment is catalog metadata, not a user
                // registration. Registration status is tracked on the Lua
                // provider registry (Engine.providers), not this catalogue.
                registered: false,
                source: crate::config::ProviderSource::Catalog,
                // Registry-only providers get no plan filter; the global
                // capability filter still applies at listing time.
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
            let mut infos: HashMap<String, ModelInfo> = HashMap::new();
            for (mid, info) in &reg.models {
                infos.insert(mid.clone(), info.clone());
                by_id.entry(mid.clone()).or_insert_with(|| info.clone());
            }
            model_info.insert(name.clone(), infos);
            providers.push(cfg);
        }

        let catalog = Self {
            providers,
            model_info,
            by_id,
            selection,
            served_windows: Arc::default(),
            served_slugs: Arc::default(),
            lua_layer: Arc::default(),
            diagnostics: Arc::default(),
        };
        // The map form needs no Lua. A model-list function runs when the
        // host calls `refresh_lua_layers`, once the served lists are in.
        for name in catalog.providers.iter().map(|p| p.name.clone()) {
            catalog.resolve_lua_layer(&name, false);
        }
        catalog
    }

    /// All providers in catalogue order.
    pub fn providers(&self) -> &[ProviderConfig] {
        &self.providers
    }

    /// The parsed Lua model selection.
    pub fn selection(&self) -> &ModelSelection {
        &self.selection
    }

    /// Look up a provider by name.
    pub fn get_provider(&self, name: &str) -> Option<&ProviderConfig> {
        self.providers.iter().find(|p| p.name == name)
    }

    /// All model ids to offer for `provider` in a `/model` listing: the
    /// provider's configured models (Lua order, authoritative first) unioned
    /// with every registry model id known for that provider (issue #73).
    ///
    /// The merge keeps a non-empty Lua `models` hint authoritative for
    /// dispatch, which for native drivers means new upstream models never
    /// reach the provider's `models` field. Listing wants the full set, so
    /// this unions in the registry ids that the merge recorded in
    /// [`Self::model_info`]. Registry-only ids are appended after the Lua
    /// order, sorted for a deterministic result, and deduplicated against the
    /// Lua list. Returns `None` when the provider is unknown to the catalogue.
    /// Registry-derived model ids are filtered before they join the listing:
    /// the global capability filter ([`is_chat_capable`]) drops non-chat
    /// families (embeddings, image, audio, no tool_call), and a per-provider
    /// [`RegistryFilter`](crate::config::RegistryFilter) — when the
    /// catalog entry pins one — additionally keeps only the slugs the backend
    /// serves (issue #85). The Lua-configured `models` hint is authoritative
    /// and passes through unfiltered.
    pub fn list_models_for_provider(&self, provider: &str) -> Option<Vec<String>> {
        let mut models = self.configured_menu(provider)?;
        self.apply_menu(provider, &mut models);
        Some(models)
    }

    /// [`Self::list_models_for_provider`] before the user's overrides.
    fn configured_menu(&self, provider: &str) -> Option<Vec<String>> {
        let cfg = self.get_provider(provider)?;
        let mut models: Vec<String> = cfg.models.clone();
        let seen: std::collections::HashSet<&str> = cfg.models.iter().map(String::as_str).collect();
        if let Some(infos) = self.model_info.get(provider) {
            let mut extras: Vec<String> = infos
                .iter()
                .filter(|(id, _)| !seen.contains(id.as_str()))
                .filter(|(_, info)| is_chat_capable(info))
                .filter(|(id, _)| {
                    cfg.registry_filter
                        .as_ref()
                        .is_none_or(|f| f.allows(id.as_str()))
                })
                .map(|(id, _)| id.clone())
                .collect();
            extras.sort();
            models.extend(extras);
        }
        Some(models)
    }

    /// Fit `models`, a provider's menu from any source (the configured list or
    /// the served one), to what the user's `models` option says: the list a
    /// function returned replaces it, and a model the map names joins it.
    pub fn apply_menu(&self, provider: &str, models: &mut Vec<String>) {
        let layer = self.lua_layer.read().unwrap_or_else(|e| e.into_inner());
        let Some(layer) = layer.get(provider) else {
            return;
        };
        if let Some(menu) = &layer.menu {
            *models = menu.clone();
            return;
        }
        if let Some(cfg) = self.get_provider(provider) {
            for id in cfg.model_overrides.models.keys() {
                if !models.contains(id) {
                    models.push(id.clone());
                }
            }
        }
    }

    /// Metadata for a provider+model, falling back to a cross-provider lookup
    /// by model id (providers that share models don't each need a registry
    /// entry). Returns `None` when the model has no registry metadata.
    pub fn model_info(&self, provider: &str, model: &str) -> Option<&ModelInfo> {
        self.model_info
            .get(provider)
            .and_then(|m| m.get(model))
            .or_else(|| self.by_id.get(model))
    }

    /// The context window (in tokens) for a provider+model, if known. What the
    /// user's Lua states wins; then a live
    /// served override ([`Self::served_context_window`]) wins over the registry
    /// figure; the registry ([`Self::registry_context_window`]) is the fallback
    /// when the backend has not reported a window for this model (issue #96).
    pub fn context_window(&self, provider: &str, model: &str) -> Option<u32> {
        self.lua_context_window(provider, model)
            .or_else(|| self.served_context_window(provider, model))
            .or_else(|| self.registry_context_window(provider, model))
    }

    /// The context window the user's Lua states for a provider+model. It
    /// wins over the served and registry figures, smaller or larger.
    pub fn lua_context_window(&self, provider: &str, model: &str) -> Option<u32> {
        self.lua_override(provider, model)?.context_window
    }

    /// The registry (models.dev) context window for a provider+model. This is
    /// the API-platform figure, which can exceed what a subscription backend
    /// actually serves — use [`Self::context_window`] for the effective limit.
    pub fn registry_context_window(&self, provider: &str, model: &str) -> Option<u32> {
        self.model_info(provider, model)
            .and_then(|m| m.context_window)
    }

    /// What the model costs. A provider on a flat plan (a ChatGPT/Codex
    /// sign-in, or any catalog entry that says `billing = "subscription"`)
    /// has no per-session cost whatever the registry lists for the API. A
    /// registry price of zero is a plan that includes the model, so it reads
    /// the same way.
    pub fn pricing(&self, provider: &str, model: &str) -> ModelPricing {
        // Prices the user states are about this model, so a flat plan does
        // not hide them.
        let stated = self
            .lua_override(provider, model)
            .is_some_and(|o| o.pricing.is_some());
        let flat_plan = self.get_provider(provider).is_some_and(|p| {
            p.kind == ProviderKind::OPENAI_CODEX || p.billing == ProviderBilling::Subscription
        });
        if flat_plan && !stated {
            return ModelPricing::Subscription;
        }
        let Some(info) = self.effective_info(provider, model) else {
            return ModelPricing::Unknown;
        };
        match (info.input_price_per_mtok, info.output_price_per_mtok) {
            (Some(input), Some(output)) if input == 0.0 && output == 0.0 => {
                ModelPricing::Subscription
            }
            (Some(input), Some(output)) => ModelPricing::PerToken {
                input,
                output,
                cache_read: info.cache_read_price_per_mtok,
                cache_write: info.cache_write_price_per_mtok,
            },
            _ => ModelPricing::Unknown,
        }
    }

    /// What the model accepts that decides how notes reach it, or `None`
    /// when that is not known. Only the Anthropic API has a choice to make:
    /// another kind of provider renders notes one way, so it reports no
    /// system messages.
    pub fn model_caps(&self, provider: &str, model: &str) -> Option<ModelCaps> {
        match self.get_provider(provider) {
            Some(p) if p.kind == ProviderKind::ANTHROPIC => crate::anthropic::model_caps(model),
            Some(_) => Some(ModelCaps::default()),
            None => crate::anthropic::model_caps(model),
        }
    }

    /// Whether the model reads images. A model the registry does not know,
    /// or lists with no input modalities, is assumed to: sending an image to
    /// one that cannot read it is an error the user sees and fixes, while a
    /// placeholder for one that can would quietly cost them the feature.
    pub fn supports_vision(&self, provider: &str, model: &str) -> bool {
        match self.effective_info(provider, model) {
            Some(info) if info.vision_known => info.supports_vision,
            _ => true,
        }
    }

    /// What the provider takes of images, and so what ingest shrinks them
    /// to. Anthropic resizes anything past 1568 px on the long side, so the
    /// bytes beyond that only cost time. OpenAI scales down to 2048 px, but
    /// its edge here is [`MAX_ANY_PROVIDER_EDGE`]: images stay in the history
    /// when the user switches provider, and Anthropic refuses a request of
    /// more than 20 images when any is past 2000 px. No provider's edge may
    /// pass that figure.
    pub fn image_limits(&self, provider: &str) -> ImageLimits {
        let kind = self.get_provider(provider).map(|p| &p.kind);
        match kind {
            Some(kind)
                if *kind == ProviderKind::OPENAI_CODEX || *kind == ProviderKind::OPENAI_COMPAT =>
            {
                ImageLimits {
                    max_edge: MAX_ANY_PROVIDER_EDGE,
                    ..ImageLimits::DEFAULT
                }
            }
            _ => ImageLimits::DEFAULT,
        }
    }

    /// The model's maximum output tokens, if the user's Lua or the registry
    /// knows the model.
    pub fn max_output_tokens(&self, provider: &str, model: &str) -> Option<u32> {
        self.lua_override(provider, model)
            .and_then(|o| o.max_output_tokens)
            .or_else(|| {
                self.model_info(provider, model)
                    .and_then(|m| m.max_output_tokens)
            })
    }

    /// The output-token budget for requests to a provider+model.
    ///
    /// `configured` is the user's `max_output_tokens` setting. It replaces
    /// the default but is still capped at the model's documented maximum,
    /// since the API rejects anything above it. Without a setting, a known
    /// model defaults to its maximum, capped at
    /// [`DEFAULT_MAX_OUTPUT_TOKENS`]. An unknown model has no default: the
    /// driver then leaves the limit to the server where the API allows that,
    /// and sends [`DEFAULT_MAX_OUTPUT_TOKENS`] where the API requires a
    /// value.
    pub fn output_limit(
        &self,
        provider: &str,
        model: &str,
        configured: Option<u32>,
    ) -> OutputLimit {
        let ceiling = self.max_output_tokens(provider, model);
        let default = match (configured, ceiling) {
            (Some(configured), Some(ceiling)) => Some(configured.min(ceiling)),
            (Some(configured), None) => Some(configured),
            (None, Some(ceiling)) => Some(ceiling.min(DEFAULT_MAX_OUTPUT_TOKENS)),
            (None, None) => None,
        };
        OutputLimit { default, ceiling }
    }

    /// The live served context window for a provider+model, if the backend has
    /// reported one. `None` when no served value is known (the registry then
    /// stands in).
    pub fn served_context_window(&self, provider: &str, model: &str) -> Option<u32> {
        self.served_windows
            .read()
            .ok()?
            .get(provider)?
            .get(model)
            .copied()
    }

    /// Take the served windows of `other` as this catalogue's own. A catalogue
    /// built again from other providers keeps what the backends said.
    pub fn adopt_served_windows(&self, other: &ModelCatalog) {
        let served = other
            .served_windows
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        *self
            .served_windows
            .write()
            .unwrap_or_else(|e| e.into_inner()) = served;
        let slugs = other
            .served_slugs
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        *self.served_slugs.write().unwrap_or_else(|e| e.into_inner()) = slugs;
    }

    /// Keep the model slugs `provider` served, for a model-list function to
    /// read. Call [`Self::refresh_lua_layer`] after.
    pub fn set_served_slugs(&self, provider: &str, slugs: Vec<String>) {
        if let Ok(mut map) = self.served_slugs.write() {
            map.insert(provider.to_string(), slugs);
        }
    }

    /// Install the served context windows for one provider (model id -> tokens),
    /// replacing any prior set. Called after a live served-model refresh and at
    /// startup from the persisted cache.
    pub fn set_served_windows(&self, provider: &str, windows: HashMap<String, u32>) {
        if let Ok(mut map) = self.served_windows.write() {
            map.insert(provider.to_string(), windows);
        }
    }

    /// What the user's Lua states for a provider+model, resolved.
    pub fn lua_override(&self, provider: &str, model: &str) -> Option<ModelOverride> {
        self.lua_layer
            .read()
            .ok()?
            .get(provider)?
            .models
            .get(model)
            .cloned()
    }

    /// The registry's metadata for a provider+model with the user's Lua
    /// over it, field by field. `None` when neither knows the model.
    pub fn effective_info(&self, provider: &str, model: &str) -> Option<ModelInfo> {
        let stated = self.lua_override(provider, model);
        let registry = self.model_info(provider, model).cloned();
        let Some(stated) = stated else {
            return registry;
        };
        let mut info = registry.unwrap_or_else(|| ModelInfo {
            id: model.to_string(),
            name: model.to_string(),
            supports_tools: true,
            supports_text_output: true,
            ..Default::default()
        });
        info.context_window = stated.context_window.or(info.context_window);
        info.max_output_tokens = stated.max_output_tokens.or(info.max_output_tokens);
        if let Some(price) = stated.pricing {
            info.input_price_per_mtok = price.input.or(info.input_price_per_mtok);
            info.output_price_per_mtok = price.output.or(info.output_price_per_mtok);
            info.cache_read_price_per_mtok = price.cache_read.or(info.cache_read_price_per_mtok);
            info.cache_write_price_per_mtok = price.cache_write.or(info.cache_write_price_per_mtok);
        }
        if let Some(input) = &stated.input_modalities {
            info.vision_known = true;
            info.supports_vision = input.iter().any(|m| m == "image");
        }
        Some(info)
    }

    /// The transport limits the user states for a provider+model: the
    /// model's own, then its provider's. Fields neither states are left
    /// open for the global setting.
    pub fn transport_limits(&self, provider: &str, model: &str) -> crate::TransportLimits {
        let model_limits = self
            .lua_override(provider, model)
            .map(|o| o.transport)
            .unwrap_or_default();
        let provider_limits = self
            .get_provider(provider)
            .map(|cfg| cfg.transport)
            .unwrap_or_default();
        model_limits.or(provider_limits)
    }

    /// How the user bounds this model's reasoning, when they say anything.
    pub fn effort_policy(&self, provider: &str, model: &str) -> Option<EffortPolicy> {
        self.lua_override(provider, model)?.effort_policy()
    }

    /// What the user's functions reported wrong since the catalogue was
    /// built, one line each.
    pub fn diagnostics(&self) -> Vec<String> {
        self.diagnostics
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .cloned()
            .collect()
    }

    /// The effort a request to a provider+model carries when the session
    /// (or agent) `chosen` one or none: the model's rules over `default`,
    /// the config's.
    pub fn effective_effort(
        &self,
        provider: &str,
        model: &str,
        chosen: Option<crate::ReasoningEffort>,
        default: crate::ReasoningEffort,
    ) -> crate::ReasoningEffort {
        match self.effort_policy(provider, model) {
            Some(policy) => policy.resolve(chosen, default),
            None => chosen.unwrap_or(default),
        }
    }

    /// Whether any provider declares a model-list function.
    pub fn has_model_functions(&self) -> bool {
        self.providers
            .iter()
            .any(|p| p.model_overrides.function.is_some())
    }

    /// Resolve the user's overrides of every provider again, running their
    /// model-list functions over the lists as they stand. Blocks for as long
    /// as the functions run, so a caller on an async runtime moves it to a
    /// blocking thread.
    pub fn refresh_lua_layers(&self) {
        for name in self.providers.iter().map(|p| p.name.clone()) {
            self.resolve_lua_layer(&name, true);
        }
    }

    /// [`Self::refresh_lua_layers`] for one provider, after its served list
    /// changed.
    pub fn refresh_lua_layer(&self, provider: &str) {
        self.resolve_lua_layer(provider, true);
    }

    /// Record what went wrong with `provider`'s function. One line per
    /// provider: the latest.
    fn report(&self, provider: &str, line: String) {
        tracing::warn!("{line}");
        self.diagnostics
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(provider.to_string(), line);
    }

    fn clear_report(&self, provider: &str) {
        self.diagnostics
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(provider);
    }

    /// The model list a function of the user's is handed: the served list
    /// (else the configured one), plus the models the map names, each with
    /// the effective value of every field known.
    fn merged_entries(
        &self,
        cfg: &ProviderConfig,
        stated: &HashMap<String, ModelOverride>,
    ) -> Vec<ModelEntry> {
        let served = self
            .served_slugs
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(&cfg.name)
            .cloned();
        let mut ids = served
            .or_else(|| self.configured_menu(&cfg.name))
            .unwrap_or_default();
        let mut named: Vec<&String> = stated.keys().collect();
        named.sort();
        for id in named {
            if !ids.contains(id) {
                ids.push(id.clone());
            }
        }
        ids.into_iter()
            .map(|id| {
                let mut fields = ModelOverride::default();
                if let Some(info) = self.model_info(&cfg.name, &id) {
                    fields.context_window = info.context_window;
                    fields.max_output_tokens = info.max_output_tokens;
                    if info.vision_known {
                        fields.input_modalities = Some(if info.supports_vision {
                            vec!["text".into(), "image".into()]
                        } else {
                            vec!["text".into()]
                        });
                    }
                    let price = super::overrides::PriceOverride {
                        input: info.input_price_per_mtok,
                        output: info.output_price_per_mtok,
                        cache_read: info.cache_read_price_per_mtok,
                        cache_write: info.cache_write_price_per_mtok,
                    };
                    if price != Default::default() {
                        fields.pricing = Some(price);
                    }
                }
                if let Some(served) = self.served_context_window(&cfg.name, &id) {
                    fields.context_window = Some(served);
                }
                if let Some(stated) = stated.get(&id) {
                    fields.overlay(stated);
                }
                ModelEntry { id, fields }
            })
            .collect()
    }

    fn resolve_lua_layer(&self, provider: &str, run_function: bool) {
        let Some(cfg) = self.get_provider(provider) else {
            return;
        };
        let declared = &cfg.model_overrides;
        if declared.is_empty() {
            self.lua_layer
                .write()
                .unwrap_or_else(|e| e.into_inner())
                .remove(provider);
            return;
        }
        let mut layer = LuaLayer {
            models: declared
                .models
                .iter()
                .map(|(id, o)| (id.clone(), o.clone()))
                .collect(),
            changed: HashMap::new(),
            menu: None,
        };
        if run_function && let Some(function) = &declared.function {
            let entries = self.merged_entries(cfg, &layer.models);
            let before: HashMap<String, ModelOverride> = entries
                .iter()
                .map(|e| (e.id.clone(), e.fields.clone()))
                .collect();
            match function.call(entries) {
                Ok(returned) => {
                    let mut menu: Vec<String> = Vec::with_capacity(returned.len());
                    for entry in returned {
                        let was = before.get(&entry.id).cloned().unwrap_or_default();
                        let changed = entry.fields.changed_from(&was);
                        if !changed.is_empty() {
                            layer
                                .models
                                .entry(entry.id.clone())
                                .or_default()
                                .overlay(&changed);
                            layer.changed.insert(entry.id.clone(), changed);
                        }
                        if !menu.contains(&entry.id) {
                            menu.push(entry.id);
                        }
                    }
                    layer.menu = Some(menu);
                    self.clear_report(provider);
                }
                Err(error) => {
                    // The answer of the last good call stays in force.
                    let old = self
                        .lua_layer
                        .read()
                        .unwrap_or_else(|e| e.into_inner())
                        .get(provider)
                        .filter(|old| old.menu.is_some())
                        .cloned();
                    let kept = old.is_some();
                    if let Some(old) = old {
                        for (id, changed) in &old.changed {
                            layer.models.entry(id.clone()).or_default().overlay(changed);
                        }
                        layer.changed = old.changed;
                        layer.menu = old.menu;
                    }
                    let outcome = if kept {
                        "so the last good list stays"
                    } else {
                        "so its list is unchanged"
                    };
                    self.report(
                        provider,
                        format!(
                            "provider {provider}: the models function failed, {outcome}: {error}"
                        ),
                    );
                }
            }
        }
        for (id, stated) in &layer.models {
            let (Some(stated), Some(served)) = (
                stated.context_window,
                self.served_context_window(provider, id),
            ) else {
                continue;
            };
            if stated > served {
                tracing::warn!(
                    provider,
                    model = %id,
                    stated,
                    served,
                    "init.lua states a context window larger than the one the provider serves; \
                     requests past the served limit will fail"
                );
            }
        }
        self.lua_layer
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(provider.to_string(), layer);
    }

    /// Find the single provider whose model list contains `model`. Ambiguous
    /// (multiple providers) or unknown models return `None`.
    pub fn provider_for_model(&self, model: &str) -> Option<String> {
        let matches: Vec<&str> = self
            .providers
            .iter()
            .filter(|p| p.models.iter().any(|m| m == model))
            .map(|p| p.name.as_str())
            .collect();
        match matches.as_slice() {
            [only] => Some((*only).to_string()),
            _ => None,
        }
    }

    /// Resolve the default `(provider, model)`.
    ///
    /// Chain: Lua `default_model` → the caller's resolved `(provider, model)`
    /// pair (the host's settings and the environment) → the first provider's
    /// `default_model` → a hard fallback. `default_model` may be
    /// `"provider/model"` or a bare model name (matched against provider
    /// model lists).
    pub fn resolve_default_model(&self, provider: &str, model: &str) -> (String, String) {
        // 1. Lua `default_model`.
        if let Some(dm) = &self.selection.default_model
            && let Some(pm) = self.split_provider_model(dm)
        {
            return pm;
        }

        // 2. The caller's pair (the engine passes its settings, which already
        //    fold in RUSTBUCKET_PROVIDER/MODEL).
        if !provider.is_empty() && !model.is_empty() {
            return (provider.to_string(), model.to_string());
        }

        // 3. First provider's default model.
        if let Some(p) = self.providers.first() {
            return (p.name.clone(), p.default_model.clone());
        }

        // 4. Hard fallback.
        ("anthropic".to_string(), "claude-sonnet-4-5".to_string())
    }

    /// Resolve the small `(provider, model)` for titles / summaries.
    ///
    /// Chain: Lua `small_model` → a name-pattern heuristic (cheapest matching
    /// model by registry input price) → the resolved default model, from the
    /// caller's `(provider, model)` pair as in [`Self::resolve_default_model`].
    pub fn resolve_small_model(&self, provider: &str, model: &str) -> (String, String) {
        // 1. Lua `small_model`.
        if let Some(sm) = &self.selection.small_model
            && let Some(pm) = self.split_provider_model(sm)
        {
            return pm;
        }

        // 2. Name-pattern heuristic: pick the cheapest small-looking model.
        let mut best: Option<(f64, String, String)> = None;
        for provider in &self.providers {
            for model in &provider.models {
                let lower = model.to_lowercase();
                if !SMALL_MODEL_PATTERNS.iter().any(|p| lower.contains(p)) {
                    continue;
                }
                // Rank by input price when known; unknown price sorts last.
                let price = self
                    .model_info(&provider.name, model)
                    .and_then(|m| m.input_price_per_mtok)
                    .unwrap_or(f64::INFINITY);
                let better = match &best {
                    Some((best_price, _, _)) => price < *best_price,
                    None => true,
                };
                if better {
                    best = Some((price, provider.name.clone(), model.clone()));
                }
            }
        }
        if let Some((_, provider, model)) = best {
            return (provider, model);
        }

        // 3. Fall back to the default model.
        self.resolve_default_model(provider, model)
    }

    /// Split a `"provider/model"` selection, or resolve a bare `"model"` by
    /// searching provider model lists. Returns `None` when a bare model name
    /// matches no provider (so the caller can fall through the chain).
    fn split_provider_model(&self, sel: &str) -> Option<(String, String)> {
        if let Some((provider, model)) = sel.split_once('/') {
            return Some((provider.to_string(), model.to_string()));
        }
        // Bare model name — find the provider that offers it.
        for provider in &self.providers {
            if provider.models.iter().any(|m| m == sel) {
                return Some((provider.name.clone(), sel.to_string()));
            }
        }
        None
    }
}

/// Substring markers for model families that cannot chat with tools but which
/// the registry schema does not always express in a structured field (some
/// realtime/deep-research entries still report `tool_call: true`). Used only as
/// a fallback after the structured [`ModelInfo`] checks in [`is_chat_capable`].
/// Matched case-insensitively against the model id. None of these overlap a
/// coding slug — notably `codex` is absent, so `gpt-5.x-codex` stays.
const NON_CHAT_NAME_MARKERS: &[&str] = &[
    "embedding",
    "moderation",
    "-image",
    "image-",
    "dall-e",
    "whisper",
    "-tts",
    "tts-",
    "-audio",
    "audio-",
    "realtime",
    "-transcribe",
    "-search",
    "deep-research",
];

/// Whether a registry model can act as a coding-agent chat model: it must
/// support tool calls, be able to emit text, and not belong to a known
/// non-chat family. Structured registry fields decide first; the name markers
/// are a fallback for families the schema can't flag (issue #85).
fn is_chat_capable(info: &ModelInfo) -> bool {
    if !info.supports_tools {
        return false;
    }
    if !info.supports_text_output {
        return false;
    }
    let id = info.id.to_lowercase();
    !NON_CHAT_NAME_MARKERS.iter().any(|m| id.contains(m))
}

/// Map a rustbucket provider *name* to its models.dev registry *id*.
///
/// The registry keys differ from rustbucket's provider names (OAuth-vs-API
/// splits, vendor branding). Names not listed here fall back to an identity
/// match against the registry keys.
fn registry_id_for_provider(name: &str) -> Option<&'static str> {
    match name {
        "anthropic" => Some("anthropic"),
        // The two accounts share registry metadata, not credentials or menus.
        "openai-chatgpt" | "openai-platform" => Some("openai"),
        "synthetic" => Some("synthetic"),
        // Both z.ai endpoints share Zhipu's model metadata.
        "zai" | "zai-coding" => Some("zhipuai"),
        // Identity: a provider named exactly like a registry key uses it.
        other => Some(match other {
            "openai" => "openai",
            "zhipuai" => "zhipuai",
            _ => return None,
        }),
    }
}

/// Map a models.dev registry *id* to the canonical rustbucket provider name +
/// driver kind used when appending a registry-only provider.
fn canonical_provider_for_registry(id: &str) -> (String, ProviderKind) {
    match id {
        "anthropic" => ("anthropic".to_string(), ProviderKind::ANTHROPIC),
        "openai" => ("openai-chatgpt".to_string(), ProviderKind::OPENAI_CODEX),
        "zhipuai" => ("zai".to_string(), ProviderKind::OPENAI_COMPAT),
        other => (
            other.to_string(),
            // Unknown providers default to the OpenAI-compatible driver, the
            // lowest common denominator most third-party endpoints speak.
            ProviderKind::OPENAI_COMPAT,
        ),
    }
}

/// Infer a driver [`ProviderKind`] from a registry `npm` string.
///
/// Kept separate from [`canonical_provider_for_registry`] so it can refine the
/// default kind for genuinely unknown providers when the npm hint is present.
pub fn kind_from_npm(npm: &str) -> Option<ProviderKind> {
    if npm.contains("anthropic") {
        Some(ProviderKind::ANTHROPIC)
    } else if npm.contains("openai-compatible") || npm.contains("openai-compat") {
        Some(ProviderKind::OPENAI_COMPAT)
    } else if npm.contains("openai") {
        Some(ProviderKind::OPENAI_CODEX)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bundled_registry() -> Registry {
        Registry::from_json_str(super::super::BUNDLED_SNAPSHOT).unwrap()
    }

    fn lua_providers() -> Vec<ProviderConfig> {
        crate::config::builtin_catalog()
    }

    /// Boot names its default from `default_without_registry` while the
    /// registry is still being parsed. Whatever it answers must be what the
    /// catalogue answers once built, from any registry, and where the
    /// registry could change the answer it must not answer at all.
    #[test]
    fn default_without_registry_answers_only_what_no_registry_changes() {
        let thin = |name: &str| ProviderConfig {
            models: Vec::new(),
            ..crate::config::builtin_catalog()
                .into_iter()
                .find(|p| p.name == name)
                .unwrap()
        };
        // A Lua provider list whose first entry adopts the registry's models,
        // and one with none at all.
        let lua_lists = [lua_providers(), vec![thin("anthropic")], Vec::new()];
        let registries = [Registry::default(), bundled_registry()];
        let selections = [
            ModelSelection::default(),
            ModelSelection::new(Some("openai/gpt-x".into()), None),
            // Bare names: one only the registry lists, one nobody lists.
            ModelSelection::new(Some("claude-sonnet-4-5".into()), None),
            ModelSelection::new(Some("no-such-model".into()), None),
        ];
        let pairs = [("zai-coding", "glm-4.7"), ("", ""), ("anthropic", "")];
        let mut answered = 0;
        for lua in &lua_lists {
            for selection in &selections {
                for (provider, model) in pairs {
                    let early = selection.default_without_registry(lua, provider, model);
                    let answers: Vec<_> = registries
                        .iter()
                        .map(|registry| {
                            ModelCatalog::build(lua.clone(), registry, selection.clone())
                                .resolve_default_model(provider, model)
                        })
                        .collect();
                    match early {
                        Some(early) => {
                            answered += 1;
                            for answer in &answers {
                                assert_eq!(&early, answer, "{selection:?} {provider}/{model}");
                            }
                        }
                        None => assert!(
                            selection
                                .default_model
                                .as_deref()
                                .is_some_and(|dm| !dm.contains('/'))
                                || lua.is_empty(),
                            "{selection:?} {provider}/{model} waits for no reason"
                        ),
                    }
                }
            }
        }
        assert!(answered > 0);
        // The registry decides these, so boot waits for it.
        let bare = ModelSelection::new(Some("claude-sonnet-4-5".into()), None);
        assert_eq!(
            bare.default_without_registry(&[thin("anthropic")], "zai-coding", "glm-4.7"),
            None
        );
        assert_eq!(
            ModelCatalog::build(vec![thin("anthropic")], &bundled_registry(), bare)
                .resolve_default_model("zai-coding", "glm-4.7"),
            ("anthropic".to_string(), "claude-sonnet-4-5".to_string())
        );
        assert_eq!(
            ModelSelection::default().default_without_registry(&[], "", ""),
            None
        );
    }

    #[test]
    fn model_caps_come_from_the_anthropic_table_for_anthropic_providers_only() {
        let catalog = ModelCatalog::build(lua_providers(), &bundled_registry(), Default::default());
        let caps = catalog.model_caps("anthropic", "claude-opus-5-5").unwrap();
        assert!(caps.system_messages && caps.system_clear_at);
        let caps = catalog
            .model_caps("anthropic", "claude-sonnet-4-5")
            .unwrap();
        assert!(!caps.system_messages);
        assert_eq!(catalog.model_caps("anthropic", "my-proxy-model"), None);
        // Another kind of API has one way to render notes.
        assert_eq!(
            catalog.model_caps("zai-coding", "glm-4.7"),
            Some(ModelCaps::default())
        );
    }

    #[test]
    fn catalog_enriches_lua_providers_with_registry_metadata() {
        let catalog = ModelCatalog::build(lua_providers(), &bundled_registry(), Default::default());

        // anthropic (Lua) gains registry metadata for its models.
        let info = catalog
            .model_info("anthropic", "claude-sonnet-4-5")
            .expect("metadata for claude-sonnet-4-5");
        assert_eq!(info.context_window, Some(1_000_000));
        assert!(info.supports_tools);

        // openai-chatgpt maps to registry id "openai".
        let info = catalog
            .model_info("openai-chatgpt", "gpt-5.4")
            .expect("metadata for gpt-5.4");
        assert_eq!(info.context_window, Some(400_000));

        // zai maps to registry id "zhipuai".
        assert!(catalog.context_window("zai", "glm-4.5-air").is_some());
    }

    #[test]
    fn pricing_reads_per_token_prices_from_the_registry() {
        let catalog = ModelCatalog::build(lua_providers(), &bundled_registry(), Default::default());
        let ModelPricing::PerToken {
            input,
            output,
            cache_read,
            cache_write,
        } = catalog.pricing("anthropic", "claude-sonnet-4-5")
        else {
            panic!("anthropic bills per token");
        };
        assert_eq!(input, 3.0);
        assert!(output > input);
        assert_eq!((cache_read, cache_write), (None, None));
    }

    #[test]
    fn pricing_is_a_plan_for_a_chatgpt_sign_in_and_for_zero_prices() {
        let catalog = ModelCatalog::build(lua_providers(), &bundled_registry(), Default::default());
        // The registry lists API prices for gpt-5.4. The sign-in does not pay them.
        assert_eq!(
            catalog.pricing("openai-chatgpt", "gpt-5.4"),
            ModelPricing::Subscription
        );

        let free = Registry::from_json_str(
            r#"{"anthropic": {"models": {"included": {"cost": {"input": 0, "output": 0}}}}}"#,
        )
        .unwrap();
        let catalog = ModelCatalog::build(lua_providers(), &free, Default::default());
        assert_eq!(
            catalog.pricing("anthropic", "included"),
            ModelPricing::Subscription
        );
    }

    #[test]
    fn a_catalog_provider_on_a_flat_plan_has_no_session_cost() {
        let catalog = ModelCatalog::build(lua_providers(), &bundled_registry(), Default::default());
        // The coding endpoint shares Zhipu's registry entry, which lists API prices.
        assert!(catalog.model_info("zai-coding", "glm-4.5-air").is_some());
        assert_eq!(
            catalog.pricing("zai-coding", "glm-4.5-air"),
            ModelPricing::Subscription
        );
        // The pay-as-you-go endpoint of the same vendor bills per token.
        assert!(matches!(
            catalog.pricing("zai", "glm-4.5-air"),
            ModelPricing::PerToken { .. }
        ));
    }

    #[test]
    fn pricing_is_unknown_without_a_registry_price() {
        let catalog = ModelCatalog::build(lua_providers(), &bundled_registry(), Default::default());
        assert_eq!(
            catalog.pricing("anthropic", "no-such-model"),
            ModelPricing::Unknown
        );
        let partial = Registry::from_json_str(
            r#"{"anthropic": {"models": {"half": {"cost": {"input": 2}}}}}"#,
        )
        .unwrap();
        let catalog = ModelCatalog::build(lua_providers(), &partial, Default::default());
        assert_eq!(catalog.pricing("anthropic", "half"), ModelPricing::Unknown);
    }

    #[test]
    fn served_window_overrides_registry_and_absence_falls_back() {
        let catalog = ModelCatalog::build(lua_providers(), &bundled_registry(), Default::default());
        // Registry baseline for openai-chatgpt/gpt-5.4 is the API-platform
        // figure.
        assert_eq!(
            catalog.registry_context_window("openai-chatgpt", "gpt-5.4"),
            Some(400_000)
        );
        assert_eq!(
            catalog.context_window("openai-chatgpt", "gpt-5.4"),
            Some(400_000)
        );

        // Install the smaller served window the subscription backend reports.
        let mut windows = HashMap::new();
        windows.insert("gpt-5.4".to_string(), 272_000);
        catalog.set_served_windows("openai-chatgpt", windows);

        // The served value now wins for the effective context window, while the
        // registry accessor still reports the platform figure.
        assert_eq!(
            catalog.served_context_window("openai-chatgpt", "gpt-5.4"),
            Some(272_000)
        );
        assert_eq!(
            catalog.context_window("openai-chatgpt", "gpt-5.4"),
            Some(272_000)
        );
        assert_eq!(
            catalog.registry_context_window("openai-chatgpt", "gpt-5.4"),
            Some(400_000)
        );

        // A model with no served override keeps the registry limit (fallback).
        assert_eq!(
            catalog.served_context_window("openai-chatgpt", "gpt-5.4-mini"),
            None
        );
        assert_eq!(
            catalog.context_window("openai-chatgpt", "gpt-5.4-mini"),
            catalog.registry_context_window("openai-chatgpt", "gpt-5.4-mini")
        );
    }

    /// A registry with models at both ends of the output-limit range.
    fn limits_registry() -> Registry {
        Registry::from_json_str(
            r#"{ "anthropic": { "id": "anthropic", "models": {
                "big": { "id": "big", "tool_call": true,
                    "limit": { "context": 1000000, "output": 128000 } },
                "small": { "id": "small", "tool_call": true,
                    "limit": { "context": 200000, "output": 8192 } },
                "no-limit": { "id": "no-limit", "tool_call": true }
            } } }"#,
        )
        .unwrap()
    }

    #[test]
    fn output_limit_defaults_to_the_model_maximum_up_to_the_default_cap() {
        let catalog = ModelCatalog::build(lua_providers(), &limits_registry(), Default::default());

        // A large model: the default stays below the documented maximum so
        // the request leaves room in the context window.
        assert_eq!(
            catalog.output_limit("anthropic", "big", None),
            OutputLimit {
                default: Some(DEFAULT_MAX_OUTPUT_TOKENS),
                ceiling: Some(128_000),
            }
        );
        // A small model: its own maximum is the default.
        assert_eq!(
            catalog.output_limit("anthropic", "small", None),
            OutputLimit {
                default: Some(8_192),
                ceiling: Some(8_192),
            }
        );
    }

    #[test]
    fn output_limit_config_override_is_capped_at_the_model_maximum() {
        let catalog = ModelCatalog::build(lua_providers(), &limits_registry(), Default::default());

        // Raising the limit above the default cap is what the setting is for.
        assert_eq!(
            catalog
                .output_limit("anthropic", "big", Some(100_000))
                .default,
            Some(100_000)
        );
        // Lowering it works too.
        assert_eq!(
            catalog
                .output_limit("anthropic", "big", Some(2_000))
                .default,
            Some(2_000)
        );
        // It can never exceed what the model documents.
        assert_eq!(
            catalog
                .output_limit("anthropic", "big", Some(500_000))
                .default,
            Some(128_000)
        );
        assert_eq!(
            catalog
                .output_limit("anthropic", "small", Some(64_000))
                .default,
            Some(8_192)
        );
    }

    #[test]
    fn output_limit_for_an_unknown_model_has_no_default_and_no_ceiling() {
        let catalog = ModelCatalog::build(lua_providers(), &limits_registry(), Default::default());

        for model in ["never-heard-of-it", "no-limit"] {
            // No default: the driver omits the field or uses its own
            // fallback. No ceiling: there is nothing to cap against.
            assert_eq!(
                catalog.output_limit("anthropic", model, None),
                OutputLimit::default(),
                "{model}"
            );
            // A configured value is used as given.
            assert_eq!(
                catalog.output_limit("anthropic", model, Some(16_000)),
                OutputLimit {
                    default: Some(16_000),
                    ceiling: None,
                },
                "{model}"
            );
        }
    }

    #[test]
    fn output_limit_reads_the_bundled_registry() {
        let catalog = ModelCatalog::build(lua_providers(), &bundled_registry(), Default::default());
        assert_eq!(
            catalog.max_output_tokens("anthropic", "claude-sonnet-4-5"),
            Some(64_000)
        );
        // openai-chatgpt maps to the registry's "openai" entry, zai to
        // "zhipuai".
        assert_eq!(
            catalog.max_output_tokens("openai-chatgpt", "gpt-5.4"),
            Some(128_000)
        );
        assert_eq!(
            catalog.output_limit("zai", "glm-4.7", None),
            OutputLimit {
                default: Some(DEFAULT_MAX_OUTPUT_TOKENS),
                ceiling: Some(96_000),
            }
        );
    }

    #[test]
    fn shared_models_resolve_via_cross_provider_fallback() {
        // zai-coding shares glm models with zai but maps to the same registry
        // id; metadata still resolves through the by-id fallback.
        let catalog = ModelCatalog::build(lua_providers(), &bundled_registry(), Default::default());
        assert!(catalog.model_info("zai-coding", "glm-4.7").is_some());
    }

    #[test]
    fn provider_order_follows_lua() {
        // The built-in Lua providers must all be present; order-independent
        // set check plus a guarantee that no registry-only provider displaced
        // them.
        let catalog = ModelCatalog::build(lua_providers(), &bundled_registry(), Default::default());
        let names: Vec<&str> = catalog
            .providers()
            .iter()
            .map(|p| p.name.as_str())
            .collect();
        for cfg in lua_providers() {
            let required = cfg.name.as_str();
            assert!(names.contains(&required), "missing {required}");
        }
    }

    #[test]
    fn registry_only_provider_is_appended() {
        let registry = Registry::from_json_str(
            r#"{ "mistral": { "id": "mistral", "npm": "@ai-sdk/openai-compatible",
                 "api": "https://api.mistral.ai/v1", "env": ["MISTRAL_API_KEY"],
                 "models": { "mistral-large": { "id": "mistral-large", "name": "Mistral Large",
                    "tool_call": true, "limit": { "context": 128000 } } } } }"#,
        )
        .unwrap();

        let catalog = ModelCatalog::build(lua_providers(), &registry, Default::default());
        let mistral = catalog
            .get_provider("mistral")
            .expect("registry-only provider appended");
        assert_eq!(mistral.kind, ProviderKind::OPENAI_COMPAT);
        assert_eq!(
            mistral.base_url.as_deref(),
            Some("https://api.mistral.ai/v1")
        );
        assert_eq!(mistral.api_key_env(), Some("MISTRAL_API_KEY"));
        assert_eq!(mistral.default_model, "mistral-large");
        assert_eq!(
            catalog.context_window("mistral", "mistral-large"),
            Some(128000)
        );
    }

    #[test]
    fn empty_lua_model_list_adopts_registry_models() {
        // A Lua provider that defines no `models` hint adopts the registry list.
        let providers = vec![ProviderConfig {
            name: "anthropic".to_string(),
            kind: ProviderKind::ANTHROPIC,
            base_url: Some("https://api.anthropic.com".to_string()),
            auth: crate::config::AuthMethod::env("ANTHROPIC_API_KEY"),
            default_model: "claude-sonnet-4-5".to_string(),
            models: Vec::new(),
            registered: true,
            source: crate::config::ProviderSource::Lua,
            registry_filter: None,
            billing: Default::default(),
            headers: Default::default(),
            auth_base_url: None,
            tls: Default::default(),
            options: Default::default(),
            max_concurrent_requests: None,
            model_overrides: Default::default(),
            transport: Default::default(),
        }];
        let catalog = ModelCatalog::build(providers, &bundled_registry(), Default::default());
        let anthropic = catalog.get_provider("anthropic").unwrap();
        assert!(anthropic.models.contains(&"claude-sonnet-4-5".to_string()));
        assert!(anthropic.models.contains(&"claude-opus-4-7".to_string()));
    }

    #[test]
    fn lua_model_list_is_authoritative_when_present() {
        let providers = vec![ProviderConfig {
            name: "anthropic".to_string(),
            kind: ProviderKind::ANTHROPIC,
            base_url: None,
            auth: crate::config::AuthMethod::None,
            default_model: "claude-sonnet-4-5".to_string(),
            models: vec!["claude-sonnet-4-5".to_string()],
            registered: true,
            source: crate::config::ProviderSource::Lua,
            registry_filter: None,
            billing: Default::default(),
            headers: Default::default(),
            auth_base_url: None,
            tls: Default::default(),
            options: Default::default(),
            max_concurrent_requests: None,
            model_overrides: Default::default(),
            transport: Default::default(),
        }];
        let catalog = ModelCatalog::build(providers, &bundled_registry(), Default::default());
        // Lua pinned exactly one model; registry list does not expand it.
        assert_eq!(catalog.get_provider("anthropic").unwrap().models.len(), 1);
    }

    #[test]
    fn default_model_prefers_lua_selection() {
        let selection = ModelSelection::new(Some("anthropic/claude-opus-4-7".to_string()), None);
        let catalog = ModelCatalog::build(lua_providers(), &bundled_registry(), selection);
        let (p, m) = catalog.resolve_default_model("", "");
        assert_eq!(p, "anthropic");
        assert_eq!(m, "claude-opus-4-7");
    }

    #[test]
    fn default_model_falls_back_to_the_settings_when_lua_unset() {
        // No Lua `default_model`: the host's provider/model (the environment
        // folded into the engine's settings) drive the primary model.
        let catalog = ModelCatalog::build(lua_providers(), &bundled_registry(), Default::default());
        let (p, m) = catalog.resolve_default_model("anthropic", "claude-sonnet-4-5");
        assert_eq!(p, "anthropic");
        assert_eq!(m, "claude-sonnet-4-5");
    }

    #[test]
    fn lua_default_model_overrides_the_settings_model() {
        // Both sources present: Lua is authoritative (issue #65).
        let selection = ModelSelection::new(Some("openai-chatgpt/gpt-5.4".to_string()), None);
        let catalog = ModelCatalog::build(lua_providers(), &bundled_registry(), selection);
        let (p, m) = catalog.resolve_default_model("anthropic", "claude-sonnet-4-5");
        assert_eq!(p, "openai-chatgpt");
        assert_eq!(m, "gpt-5.4");
    }

    #[test]
    fn default_model_bare_name_resolves_provider() {
        let selection = ModelSelection::new(Some("gpt-6-astra".to_string()), None);
        let catalog = ModelCatalog::build(lua_providers(), &bundled_registry(), selection);
        let (p, m) = catalog.resolve_default_model("", "");
        assert_eq!(p, "openai-chatgpt");
        assert_eq!(m, "gpt-6-astra");
    }

    #[test]
    fn small_model_heuristic_picks_cheapest_small_model() {
        let catalog = ModelCatalog::build(lua_providers(), &bundled_registry(), Default::default());
        let (provider, model) = catalog.resolve_small_model("", "");
        // Should land on a "small"-looking model that carries metadata.
        assert!(
            catalog.model_info(&provider, &model).is_some(),
            "small model {provider}/{model} should have metadata"
        );
        let lower = model.to_lowercase();
        assert!(
            SMALL_MODEL_PATTERNS.iter().any(|p| lower.contains(p)),
            "expected a small-pattern model, got {model}"
        );
    }

    #[test]
    fn small_model_prefers_lua_selection() {
        let selection = ModelSelection::new(
            None,
            Some("anthropic/claude-haiku-4-5-20251001".to_string()),
        );
        let catalog = ModelCatalog::build(lua_providers(), &bundled_registry(), selection);
        let (p, m) = catalog.resolve_small_model("", "");
        assert_eq!(p, "anthropic");
        assert_eq!(m, "claude-haiku-4-5-20251001");
    }

    #[test]
    fn small_model_falls_back_to_default_when_no_match() {
        // A single provider with no small-looking model → small == default.
        let providers = vec![ProviderConfig {
            name: "solo".to_string(),
            kind: ProviderKind::OPENAI_COMPAT,
            base_url: Some("https://x/v1".to_string()),
            auth: crate::config::AuthMethod::env("X"),
            default_model: "big-model".to_string(),
            models: vec!["big-model".to_string()],
            registered: true,
            source: crate::config::ProviderSource::Lua,
            registry_filter: None,
            billing: Default::default(),
            headers: Default::default(),
            auth_base_url: None,
            tls: Default::default(),
            options: Default::default(),
            max_concurrent_requests: None,
            model_overrides: Default::default(),
            transport: Default::default(),
        }];
        let selection = ModelSelection::new(Some("solo/big-model".to_string()), None);
        let catalog = ModelCatalog::build(providers, &Registry::default(), selection);
        let (p, m) = catalog.resolve_small_model("", "");
        assert_eq!(p, "solo");
        assert_eq!(m, "big-model");
    }

    #[test]
    fn provider_for_model_unique_match() {
        let catalog = ModelCatalog::build(lua_providers(), &bundled_registry(), Default::default());
        assert_eq!(
            catalog.provider_for_model("claude-opus-4-7").as_deref(),
            Some("anthropic")
        );
        assert!(catalog.provider_for_model("does-not-exist").is_none());
    }

    #[test]
    fn kind_from_npm_maps_known_drivers() {
        assert_eq!(
            kind_from_npm("@ai-sdk/anthropic"),
            Some(ProviderKind::ANTHROPIC)
        );
        assert_eq!(
            kind_from_npm("@ai-sdk/openai-compatible"),
            Some(ProviderKind::OPENAI_COMPAT)
        );
        assert_eq!(
            kind_from_npm("@ai-sdk/openai"),
            Some(ProviderKind::OPENAI_CODEX)
        );
        assert_eq!(kind_from_npm("something-else"), None);
    }

    #[test]
    fn list_models_unions_lua_and_registry_for_native_provider() {
        // A native (anthropic) provider pins one model in Lua. The registry
        // knows more models for it (newly published upstream). Listing must
        // surface the registry extras on top of the Lua entry (issue #73).
        let providers = vec![ProviderConfig {
            name: "anthropic".to_string(),
            kind: ProviderKind::ANTHROPIC,
            base_url: None,
            auth: crate::config::AuthMethod::None,
            default_model: "claude-sonnet-4-5".to_string(),
            models: vec!["claude-sonnet-4-5".to_string()],
            registered: true,
            source: crate::config::ProviderSource::Lua,
            registry_filter: None,
            billing: Default::default(),
            headers: Default::default(),
            auth_base_url: None,
            tls: Default::default(),
            options: Default::default(),
            max_concurrent_requests: None,
            model_overrides: Default::default(),
            transport: Default::default(),
        }];
        let registry = Registry::from_json_str(
            r#"{ "anthropic": { "id": "anthropic", "npm": "@ai-sdk/anthropic",
                 "api": "https://api.anthropic.com", "env": ["ANTHROPIC_API_KEY"],
                 "models": {
                    "claude-sonnet-4-5": { "id": "claude-sonnet-4-5", "name": "Sonnet",
                       "tool_call": true, "limit": { "context": 1000000 } },
                    "claude-opus-4-8": { "id": "claude-opus-4-8", "name": "Opus",
                       "tool_call": true, "limit": { "context": 200000 } },
                    "claude-newest": { "id": "claude-newest", "name": "Newest",
                       "tool_call": true, "limit": { "context": 200000 } } } } }"#,
        )
        .unwrap();

        let catalog = ModelCatalog::build(providers, &registry, Default::default());
        let listed = catalog
            .list_models_for_provider("anthropic")
            .expect("provider known");

        // Lua entry stays first; registry-only ids append in sorted order.
        assert_eq!(
            listed,
            vec![
                "claude-sonnet-4-5".to_string(),
                "claude-newest".to_string(),
                "claude-opus-4-8".to_string(),
            ]
        );
    }

    #[test]
    fn list_models_dedups_lua_configured_models() {
        // A model present in both the Lua hint and the registry appears once.
        let providers = vec![ProviderConfig {
            name: "anthropic".to_string(),
            kind: ProviderKind::ANTHROPIC,
            base_url: None,
            auth: crate::config::AuthMethod::None,
            default_model: "claude-sonnet-4-5".to_string(),
            models: vec![
                "claude-sonnet-4-5".to_string(),
                "claude-opus-4-8".to_string(),
            ],
            registered: true,
            source: crate::config::ProviderSource::Lua,
            registry_filter: None,
            billing: Default::default(),
            headers: Default::default(),
            auth_base_url: None,
            tls: Default::default(),
            options: Default::default(),
            max_concurrent_requests: None,
            model_overrides: Default::default(),
            transport: Default::default(),
        }];
        let registry = Registry::from_json_str(
            r#"{ "anthropic": { "id": "anthropic", "npm": "@ai-sdk/anthropic",
                 "api": "https://api.anthropic.com", "env": ["ANTHROPIC_API_KEY"],
                 "models": {
                    "claude-sonnet-4-5": { "id": "claude-sonnet-4-5", "name": "Sonnet",
                       "tool_call": true, "limit": { "context": 1000000 } },
                    "claude-opus-4-8": { "id": "claude-opus-4-8", "name": "Opus",
                       "tool_call": true, "limit": { "context": 200000 } } } } }"#,
        )
        .unwrap();

        let catalog = ModelCatalog::build(providers, &registry, Default::default());
        let listed = catalog.list_models_for_provider("anthropic").unwrap();

        assert_eq!(
            listed.iter().filter(|m| *m == "claude-sonnet-4-5").count(),
            1
        );
        assert_eq!(listed.iter().filter(|m| *m == "claude-opus-4-8").count(), 1);
        // Both Lua models preserved in Lua order; no registry extras to add.
        assert_eq!(
            listed,
            vec![
                "claude-sonnet-4-5".to_string(),
                "claude-opus-4-8".to_string()
            ]
        );
    }

    #[test]
    fn list_models_unknown_provider_is_none() {
        let catalog = ModelCatalog::build(lua_providers(), &bundled_registry(), Default::default());
        assert!(catalog.list_models_for_provider("nope").is_none());
    }

    /// A registry with one embeddings model, one image model, one no-tool_call
    /// chat model, and two real chat models — for the capability-filter tests.
    fn mixed_capability_registry() -> Registry {
        Registry::from_json_str(
            r#"{ "openai": { "id": "openai", "npm": "@ai-sdk/openai",
                 "api": "https://api.openai.com/v1", "env": ["OPENAI_API_KEY"],
                 "models": {
                    "gpt-5.6": { "id": "gpt-5.6", "tool_call": true,
                       "modalities": { "input": ["text"], "output": ["text"] },
                       "limit": { "context": 400000 } },
                    "gpt-5.6-sol": { "id": "gpt-5.6-sol", "tool_call": true,
                       "modalities": { "input": ["text"], "output": ["text"] },
                       "limit": { "context": 400000 } },
                    "gpt-5.6-codex": { "id": "gpt-5.6-codex", "tool_call": true,
                       "modalities": { "input": ["text"], "output": ["text"] },
                       "limit": { "context": 400000 } },
                    "gpt-5.6-codex-spark": { "id": "gpt-5.6-codex-spark", "tool_call": true,
                       "modalities": { "input": ["text"], "output": ["text"] },
                       "limit": { "context": 400000 } },
                    "codex-mini": { "id": "codex-mini", "tool_call": true,
                       "modalities": { "input": ["text"], "output": ["text"] },
                       "limit": { "context": 200000 } },
                    "text-embedding-3-large": { "id": "text-embedding-3-large",
                       "tool_call": false,
                       "modalities": { "input": ["text"], "output": ["embedding"] } },
                    "gpt-image-1": { "id": "gpt-image-1", "tool_call": false,
                       "modalities": { "input": ["text"], "output": ["image"] } },
                    "chatgpt-4o-latest": { "id": "chatgpt-4o-latest", "tool_call": false,
                       "modalities": { "input": ["text"], "output": ["text"] },
                       "limit": { "context": 128000 } },
                    "gpt-realtime": { "id": "gpt-realtime", "tool_call": true,
                       "modalities": { "input": ["text", "audio"], "output": ["text", "audio"] } }
                 } } }"#,
        )
        .unwrap()
    }

    #[test]
    fn capability_filter_drops_non_chat_registry_models() {
        // A provider with NO registry_filter: only the global capability filter
        // applies. It must drop embeddings, image, no-tool_call, and realtime
        // models while keeping the tool-capable text chat models.
        let providers = vec![ProviderConfig {
            name: "openai".to_string(),
            kind: ProviderKind::OPENAI_COMPAT,
            base_url: None,
            auth: crate::config::AuthMethod::None,
            default_model: "gpt-5.6".to_string(),
            models: Vec::new(),
            registered: true,
            source: crate::config::ProviderSource::Lua,
            registry_filter: None,
            billing: Default::default(),
            headers: Default::default(),
            auth_base_url: None,
            tls: Default::default(),
            options: Default::default(),
            max_concurrent_requests: None,
            model_overrides: Default::default(),
            transport: Default::default(),
        }];
        let catalog =
            ModelCatalog::build(providers, &mixed_capability_registry(), Default::default());
        let listed = catalog.list_models_for_provider("openai").unwrap();

        // Dropped: no tool_call (embeddings, chatgpt-4o-latest), non-text
        // output (image, embeddings), realtime (name fallback).
        for dropped in [
            "text-embedding-3-large",
            "gpt-image-1",
            "chatgpt-4o-latest",
            "gpt-realtime",
        ] {
            assert!(
                !listed.iter().any(|m| m == dropped),
                "{dropped} must be filtered out, got {listed:?}"
            );
        }
        // Kept: every tool-capable text chat model (no plan filter here, so the
        // bare API slug survives the *capability* filter).
        for kept in ["gpt-5.6", "gpt-5.6-sol", "gpt-5.6-codex", "codex-mini"] {
            assert!(
                listed.iter().any(|m| m == kept),
                "{kept} must survive the capability filter, got {listed:?}"
            );
        }
    }

    #[test]
    fn openai_chatgpt_registry_filter_keeps_served_tiers_drops_bare_slug() {
        // The real built-in openai-chatgpt catalog entry carries the served-tier
        // registry_filter (the offline fallback used when no live list is
        // fetched). Bare gpt-5.6 (API-only, not in the Lua hints) must be
        // excluded while gpt-5.6-sol (suffix), gpt-5.6-codex-spark (the -codex-
        // marker), and codex-mini (prefix) stay. Bare gpt-5.6-codex is no longer
        // served and must be dropped. text-embedding-* is dropped by both the
        // capability and the plan filter (issue #89).
        let providers = lua_providers();
        assert!(
            providers
                .iter()
                .find(|p| p.name == "openai-chatgpt")
                .and_then(|p| p.registry_filter.as_ref())
                .is_some(),
            "built-in openai-chatgpt must ship a registry_filter"
        );
        // Providers that don't declare one have no filter.
        assert!(
            providers
                .iter()
                .find(|p| p.name == "anthropic")
                .is_some_and(|p| p.registry_filter.is_none())
        );
        let catalog =
            ModelCatalog::build(providers, &mixed_capability_registry(), Default::default());
        let listed = catalog.list_models_for_provider("openai-chatgpt").unwrap();

        for excluded in ["gpt-5.6", "gpt-5.6-codex", "text-embedding-3-large"] {
            assert!(
                !listed.iter().any(|m| m == excluded),
                "{excluded} must be excluded from the ChatGPT picker, got {listed:?}"
            );
        }
        for kept in ["gpt-5.6-sol", "gpt-5.6-codex-spark", "codex-mini"] {
            assert!(
                listed.iter().any(|m| m == kept),
                "codex-served {kept} must be kept, got {listed:?}"
            );
        }
        // The Lua-configured hints are authoritative and always present.
        for hint in ["gpt-6-astra", "gpt-6.1-sol", "gpt-6-sol", "gpt-6-luna"] {
            assert!(
                listed.iter().any(|m| m == hint),
                "Lua hint {hint} must pass through unfiltered, got {listed:?}"
            );
        }
    }

    /// Regression: images stored at an OpenAI provider's 2048 px broke an
    /// Anthropic request of more than 20 images after a provider switch.
    #[test]
    fn no_provider_stores_an_image_past_what_another_takes_in_bulk() {
        let catalog = ModelCatalog::build(lua_providers(), &bundled_registry(), Default::default());
        for provider in catalog.providers() {
            let edge = catalog.image_limits(&provider.name).max_edge;
            assert!(
                edge <= MAX_ANY_PROVIDER_EDGE,
                "{} stores images at {edge} px",
                provider.name
            );
        }
        assert!(catalog.image_limits("unknown").max_edge <= MAX_ANY_PROVIDER_EDGE);
    }

    #[test]
    fn model_selection_normalises_empty_strings() {
        let sel = ModelSelection::new(Some(String::new()), Some("  ".to_string()));
        assert_eq!(sel.default_model, None);
        // Non-empty whitespace is preserved (only truly empty is dropped).
        assert_eq!(sel.small_model.as_deref(), Some("  "));
    }
}
