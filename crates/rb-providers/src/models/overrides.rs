//! Model metadata the user's Lua states, the last layer of the catalog.
//!
//! Layer order, later wins: the bundled snapshot, the models.dev registry,
//! the list the endpoint serves, then these. A Lua value wins even when it
//! is smaller than what the provider serves (a clamp that keeps a ChatGPT
//! model out of its larger-window tier), and even when it is larger (the
//! catalog logs that requests past the real limit will fail).
//!
//! A provider declares its overrides as a map of model id to
//! [`ModelOverride`], a function over the merged model list, or both. The
//! function is a [`ModelsFunction`]: this crate never names Lua.

use crate::ReasoningEffort;
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

/// Whether the model reasons, as far as the user knows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Thinking {
    /// The model thinks on every request and cannot be told not to, so a
    /// request never goes out at `off`.
    Always,
    /// The model thinks when asked to.
    Optional,
    /// The model has no thinking, so every request goes out at `off`.
    Never,
}

impl Thinking {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Always => "always",
            Self::Optional => "optional",
            Self::Never => "never",
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        [Self::Always, Self::Optional, Self::Never]
            .into_iter()
            .find(|t| t.as_str() == name)
    }
}

/// Prices in USD per million tokens. A field left `None` keeps the layer
/// below it.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct PriceOverride {
    pub input: Option<f64>,
    pub output: Option<f64>,
    pub cache_read: Option<f64>,
    pub cache_write: Option<f64>,
}

impl PriceOverride {
    fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    fn overlay(&mut self, later: &Self) {
        self.input = later.input.or(self.input);
        self.output = later.output.or(self.output);
        self.cache_read = later.cache_read.or(self.cache_read);
        self.cache_write = later.cache_write.or(self.cache_write);
    }
}

/// The fields of a model the user can state. `None` leaves the layer below
/// in place, so a map entry applies per field.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ModelOverride {
    pub context_window: Option<u32>,
    pub max_output_tokens: Option<u32>,
    /// The levels the model accepts, `off` among them when it can be turned
    /// off.
    pub efforts: Option<Vec<ReasoningEffort>>,
    /// Explicit per-level values for Chat Completions `reasoning_effort`.
    pub effort_names: Option<HashMap<ReasoningEffort, String>>,
    pub default_effort: Option<ReasoningEffort>,
    pub thinking: Option<Thinking>,
    /// Input modalities (`text`, `image`, ...).
    pub input_modalities: Option<Vec<String>>,
    pub pricing: Option<PriceOverride>,
    /// Retry and idle-timeout limits for requests to this model.
    pub transport: crate::TransportLimits,
}

impl ModelOverride {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    /// Put the fields `later` states over this one's.
    pub fn overlay(&mut self, later: &ModelOverride) {
        self.context_window = later.context_window.or(self.context_window);
        self.max_output_tokens = later.max_output_tokens.or(self.max_output_tokens);
        if later.efforts.is_some() {
            self.efforts = later.efforts.clone();
        }
        if later.effort_names.is_some() {
            self.effort_names = later.effort_names.clone();
        }
        self.default_effort = later.default_effort.or(self.default_effort);
        self.thinking = later.thinking.or(self.thinking);
        if later.input_modalities.is_some() {
            self.input_modalities = later.input_modalities.clone();
        }
        if let Some(price) = &later.pricing {
            self.pricing
                .get_or_insert_with(PriceOverride::default)
                .overlay(price);
        }
        self.transport = later.transport.or(self.transport);
    }

    /// The fields of `self` that differ from `before`: what a function
    /// changed in the entry it was handed.
    pub fn changed_from(&self, before: &ModelOverride) -> ModelOverride {
        fn differs<T: PartialEq + Clone>(now: &Option<T>, was: &Option<T>) -> Option<T> {
            if now == was { None } else { now.clone() }
        }
        let pricing = match (&self.pricing, &before.pricing) {
            (Some(now), was) => {
                let was = (*was).unwrap_or_default();
                let changed = PriceOverride {
                    input: differs(&now.input, &was.input),
                    output: differs(&now.output, &was.output),
                    cache_read: differs(&now.cache_read, &was.cache_read),
                    cache_write: differs(&now.cache_write, &was.cache_write),
                };
                (!changed.is_empty()).then_some(changed)
            }
            (None, _) => None,
        };
        ModelOverride {
            context_window: differs(&self.context_window, &before.context_window),
            max_output_tokens: differs(&self.max_output_tokens, &before.max_output_tokens),
            efforts: differs(&self.efforts, &before.efforts),
            effort_names: differs(&self.effort_names, &before.effort_names),
            default_effort: differs(&self.default_effort, &before.default_effort),
            thinking: differs(&self.thinking, &before.thinking),
            input_modalities: differs(&self.input_modalities, &before.input_modalities),
            pricing,
            transport: crate::TransportLimits {
                max_retries: differs(&self.transport.max_retries, &before.transport.max_retries),
                max_retry_delay_secs: differs(
                    &self.transport.max_retry_delay_secs,
                    &before.transport.max_retry_delay_secs,
                ),
                stream_idle_timeout_secs: differs(
                    &self.transport.stream_idle_timeout_secs,
                    &before.transport.stream_idle_timeout_secs,
                ),
            },
        }
    }

    /// The reasoning rules of this model, when it states any.
    pub fn effort_policy(&self) -> Option<EffortPolicy> {
        let policy = EffortPolicy {
            efforts: self.efforts.clone(),
            effort_names: self.effort_names.clone(),
            default_effort: self.default_effort,
            thinking: self.thinking,
        };
        (policy.efforts.is_some()
            || policy.effort_names.is_some()
            || policy.default_effort.is_some()
            || policy.thinking.is_some())
        .then_some(policy)
    }
}

/// One model of the merged list, as a function sees and returns it: the id
/// and the effective value of each field known.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ModelEntry {
    pub id: String,
    pub fields: ModelOverride,
}

/// The function a provider's `models` option can be: it gets the merged
/// list and returns the list to use. An error keeps the list unchanged.
/// Clones share the function.
#[derive(Clone)]
pub struct ModelsFunction(Arc<ModelsCall>);

type ModelsCall = dyn Fn(Vec<ModelEntry>) -> Result<Vec<ModelEntry>, String> + Send + Sync;

impl ModelsFunction {
    pub fn new(
        call: impl Fn(Vec<ModelEntry>) -> Result<Vec<ModelEntry>, String> + Send + Sync + 'static,
    ) -> Self {
        Self(Arc::new(call))
    }

    pub fn call(&self, list: Vec<ModelEntry>) -> Result<Vec<ModelEntry>, String> {
        (self.0)(list)
    }
}

impl std::fmt::Debug for ModelsFunction {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ModelsFunction")
    }
}

/// What one provider declares about its models.
#[derive(Clone, Debug, Default)]
pub struct ModelOverrides {
    /// Per model, from the map form of `models`.
    pub models: BTreeMap<String, ModelOverride>,
    /// From the function form of `models`.
    pub function: Option<ModelsFunction>,
}

impl ModelOverrides {
    pub fn is_empty(&self) -> bool {
        self.models.is_empty() && self.function.is_none()
    }
}

/// How a model's reasoning is bounded: the part of a [`ModelOverride`] a
/// turn applies before a request goes to the driver.
#[derive(Clone, Debug, PartialEq)]
pub struct EffortPolicy {
    pub effort_names: Option<HashMap<ReasoningEffort, String>>,
    pub efforts: Option<Vec<ReasoningEffort>>,
    pub default_effort: Option<ReasoningEffort>,
    pub thinking: Option<Thinking>,
}

impl EffortPolicy {
    /// The level for a request that `chosen` (the session's or the agent's
    /// choice, when there is one) and the config's `default` leave open: the
    /// model's own `default_effort` stands in for the config's, and the
    /// rules bound the result.
    pub fn resolve(
        &self,
        chosen: Option<ReasoningEffort>,
        default: ReasoningEffort,
    ) -> ReasoningEffort {
        self.apply(chosen.or(self.default_effort).unwrap_or(default))
    }

    /// The level to send for `wanted`: itself when the model accepts it,
    /// else the nearest one it does, the lower on a tie. `thinking = "never"`
    /// sends `off`, and `thinking = "always"` never does. The driver still
    /// maps the result onto what its API takes.
    pub fn apply(&self, wanted: ReasoningEffort) -> ReasoningEffort {
        if self.thinking == Some(Thinking::Never) {
            return ReasoningEffort::Off;
        }
        let mut allowed: Vec<ReasoningEffort> = match &self.efforts {
            Some(list) => list.clone(),
            None => ReasoningEffort::ALL.to_vec(),
        };
        if self.thinking == Some(Thinking::Always) {
            allowed.retain(|e| *e != ReasoningEffort::Off);
        }
        if allowed.is_empty() || allowed.contains(&wanted) {
            return wanted;
        }
        let rank = |e: ReasoningEffort| {
            ReasoningEffort::ALL
                .iter()
                .position(|x| *x == e)
                .unwrap_or_default()
        };
        allowed
            .into_iter()
            .min_by_key(|e| (rank(*e).abs_diff(rank(wanted)), rank(*e)))
            .unwrap_or(wanted)
    }
}

/// Where a [`PolicyProvider`] finds the rules of the model it sends to.
/// Asked on every request, so a rule the user changes applies to a driver
/// built before the change.
pub trait EffortSource: Send + Sync {
    fn policy(&self, provider: &str, model: &str) -> Option<EffortPolicy>;

    /// The transport limits stated for the provider and model, model over
    /// provider. Fields the environment overrides are left open here. The
    /// driver's own limits, which are the global ones, fill the rest.
    fn transport(&self, _provider: &str, _model: &str) -> crate::TransportLimits {
        crate::TransportLimits::default()
    }
}

/// A driver whose every request carries an effort the model's rules allow.
/// The rules sit here, on the driver, so no caller can skip them: the turn
/// loop, a compaction, a title, the auto reviewer and a plugin's model call
/// all send through the same handle.
pub struct PolicyProvider {
    inner: Arc<dyn crate::Provider>,
    provider: String,
    source: Arc<dyn EffortSource>,
}

impl PolicyProvider {
    pub fn wrap(
        inner: Arc<dyn crate::Provider>,
        provider: &str,
        source: Arc<dyn EffortSource>,
    ) -> Arc<dyn crate::Provider> {
        Arc::new(Self {
            inner,
            provider: provider.to_string(),
            source,
        })
    }
}

#[async_trait::async_trait]
impl crate::Provider for PolicyProvider {
    async fn send(
        &self,
        mut request: crate::ProviderRequest,
    ) -> anyhow::Result<crate::ProviderEventStream> {
        // A request reused for another model may carry the previous
        // target's name. Resolve again after applying this model's bounds.
        request.effort_name =
            self.source
                .policy(&self.provider, &request.model)
                .and_then(|policy| {
                    request.reasoning_effort = policy.apply(request.reasoning_effort);
                    policy.effort_names?.remove(&request.reasoning_effort)
                });
        // Per request, so a session that switches model takes the new
        // model's limits on its next request. A limit the request states
        // itself wins, field by field: the auto reviewer asks for no
        // transport retries and runs its own.
        request.transport = request
            .transport
            .or(self.source.transport(&self.provider, &request.model));
        self.inner.send(request).await
    }

    async fn subscription_usage(
        &self,
    ) -> anyhow::Result<Option<rb_schema::usage::SubscriptionUsage>> {
        self.inner.subscription_usage().await
    }

    async fn list_models(&self) -> crate::ModelListing {
        self.inner.list_models().await
    }

    fn response_format_support(&self, model: &str) -> crate::ResponseFormatSupport {
        self.inner.response_format_support(model)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ReasoningEffort::*;

    fn policy(efforts: Option<Vec<ReasoningEffort>>, thinking: Option<Thinking>) -> EffortPolicy {
        EffortPolicy {
            efforts,
            default_effort: None,
            effort_names: None,
            thinking,
        }
    }

    #[test]
    fn apply_picks_the_nearest_level_the_model_accepts() {
        let p = policy(Some(vec![Low, Medium, High]), None);
        assert_eq!(p.apply(Max), High);
        assert_eq!(p.apply(Xhigh), High);
        assert_eq!(p.apply(Medium), Medium);
        // `off` is not listed, so the model cannot be turned off.
        assert_eq!(p.apply(Off), Low);
    }

    #[test]
    fn apply_prefers_the_lower_level_on_a_tie() {
        let p = policy(Some(vec![Low, High]), None);
        assert_eq!(p.apply(Medium), Low);
    }

    #[test]
    fn thinking_never_sends_off_and_always_never_does() {
        assert_eq!(policy(None, Some(Thinking::Never)).apply(High), Off);
        let always = policy(None, Some(Thinking::Always));
        assert_eq!(always.apply(Off), Low);
        assert_eq!(always.apply(High), High);
        let listed = policy(Some(vec![Off, Medium]), Some(Thinking::Always));
        assert_eq!(listed.apply(Off), Medium);
    }

    #[test]
    fn overlay_applies_per_field_and_changed_from_reports_only_differences() {
        let mut base = ModelOverride {
            context_window: Some(1_050_000),
            max_output_tokens: Some(128_000),
            pricing: Some(PriceOverride {
                input: Some(1.0),
                output: Some(2.0),
                ..Default::default()
            }),
            ..Default::default()
        };
        let later = ModelOverride {
            context_window: Some(272_000),
            pricing: Some(PriceOverride {
                output: Some(3.0),
                ..Default::default()
            }),
            ..Default::default()
        };
        let before = base.clone();
        base.overlay(&later);
        assert_eq!(base.context_window, Some(272_000));
        assert_eq!(base.max_output_tokens, Some(128_000));
        assert_eq!(base.pricing.unwrap().input, Some(1.0));
        assert_eq!(base.pricing.unwrap().output, Some(3.0));
        assert_eq!(base.changed_from(&before), later);
        assert!(before.changed_from(&before).is_empty());
    }

    /// The source's limits fill what a request leaves open, and a limit the
    /// request states wins, field by field: the auto reviewer's "no transport
    /// retries" reaches the retry layer whatever the provider's limits say.
    #[tokio::test]
    async fn a_request_s_own_transport_limits_win_field_by_field() {
        struct Limits;
        impl EffortSource for Limits {
            fn policy(&self, _: &str, _: &str) -> Option<EffortPolicy> {
                None
            }
            fn transport(&self, _: &str, _: &str) -> crate::TransportLimits {
                crate::TransportLimits {
                    max_retries: Some(5),
                    max_retry_delay_secs: None,
                    stream_idle_timeout_secs: Some(30),
                }
            }
        }
        let inner =
            crate::testing::ScriptedProvider::streams(vec![vec![crate::testing::stop(None)]]);
        let provider = PolicyProvider::wrap(inner.clone(), "p", Arc::new(Limits));
        let own = crate::ProviderRequest {
            model: "m".into(),
            transport: crate::TransportLimits {
                max_retries: Some(0),
                max_retry_delay_secs: None,
                stream_idle_timeout_secs: None,
            },
            ..Default::default()
        };
        let _ = provider.send(own).await.unwrap();
        let _ = provider
            .send(crate::ProviderRequest {
                model: "m".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        let sent = inner.requests();
        assert_eq!(
            sent[0].transport,
            crate::TransportLimits {
                max_retries: Some(0),
                max_retry_delay_secs: None,
                stream_idle_timeout_secs: Some(30),
            }
        );
        assert_eq!(
            sent[1].transport,
            crate::TransportLimits {
                max_retries: Some(5),
                max_retry_delay_secs: None,
                stream_idle_timeout_secs: Some(30),
            }
        );
    }
}
