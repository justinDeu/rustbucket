//! Model providers: the `Provider` trait, its drivers, auth and the model
//! catalog.

pub mod anthropic;
pub mod auth;
pub mod build;
#[cfg(test)]
mod codex_wire_tests;
pub mod config;
pub mod credential;
pub mod error;
pub mod fake;
#[cfg(test)]
mod image_tests;
pub mod kinds;
pub mod model_text;
pub mod models;
#[cfg(test)]
mod note_tests;
pub mod openai;
pub mod openai_compat;
pub mod openai_models;
pub mod openai_usage;
pub mod registration;
pub mod retry;
pub mod sse;
#[cfg(test)]
mod sse_props_tests;
pub mod stored;
pub mod structured;
#[doc(hidden)]
pub mod testing;
pub mod tls;
pub mod transport;

use self::config::ProviderConfig;
use anyhow::Result;
use async_trait::async_trait;
use futures_util::Stream;
pub use rb_schema::model::{ModelCaps, NoteRender, ReasoningEffort, StopReason};
use rb_schema::tool::ToolDescriptor;
pub use rb_schema::transcript::ReasoningReplay;
use rb_schema::transcript::{ContentBlock, Role};
pub use rb_schema::usage::{SubscriptionUsage, SubscriptionWindow, Usage};
use reqwest_middleware::{ClientBuilder, ClientWithMiddleware};
use reqwest_retry::{RetryTransientMiddleware, policies::ExponentialBackoff};
use std::pin::Pin;
use std::time::Duration;

pub use credential::{Availability, Credential, CredentialError, CredentialSource, Secret};
pub use error::{ProviderError, ProviderErrorKind};
pub use kinds::{HttpOptions, ProviderFactory, ProviderKinds};
pub use retry::{RetryPolicy, RetryingProvider};
pub use structured::{FormatGate, anthropic_schema, rejected_response_format};
pub use transport::{StreamOptions, TransportLimits};

/// Build a `reqwest::Client` wrapped in retry middleware, for the small
/// non-streaming calls (model lists, subscription usage).
///
/// Retries on transient failures (429 Too Many Requests, 5xx server errors,
/// network timeouts, connection resets) with exponential backoff and jitter.
/// Bounded to `max_retries` per request. Past that, the call surfaces the
/// error. Pass `0` to disable retries. The middleware does not read
/// `Retry-After` and only sees failures up to the response head.
///
/// Model requests do not use this client. They stream, so they go through
/// [`transport::streaming_client`] and are retried by [`RetryingProvider`],
/// which honors `retry-after` and also covers failures after a `200`.
pub fn build_retrying_client(
    max_retries: u32,
    cap_secs: Option<u64>,
    tls: &tls::ClientTls,
) -> ClientWithMiddleware {
    let retry_max = if cap_secs == Some(0) { 0 } else { max_retries };
    let mut policy = ExponentialBackoff::builder().build_with_max_retries(retry_max);
    if let Some(secs) = cap_secs {
        policy.max_retry_interval = policy
            .max_retry_interval
            .min(std::time::Duration::from_secs(secs));
        policy.min_retry_interval = policy.min_retry_interval.min(policy.max_retry_interval);
    }
    tracing::info!(
        max_retries = retry_max,
        "building HTTP client with retry middleware (429 + 5xx + transient)"
    );
    // Fails only when the TLS backend cannot start; `ClientTls::load` built
    // a client with the same certificate already.
    let client = tls
        .apply(reqwest::Client::builder())
        .build()
        .expect("failed to build the HTTP client");
    ClientBuilder::new(client)
        .with(RetryTransientMiddleware::new_with_policy(policy))
        .build()
}

pub type ProviderEventStream = Pin<Box<dyn Stream<Item = Result<ProviderEvent>> + Send>>;

#[async_trait]
pub trait Provider: Send + Sync {
    async fn send(&self, request: ProviderRequest) -> Result<ProviderEventStream>;

    /// Fetch account-level subscription usage, when the provider exposes one.
    ///
    /// The ChatGPT/Codex provider reports a 5-hour rolling window plus a
    /// weekly cap (the limits the ChatGPT UI shows). Account-wide, so it is
    /// surfaced separately from per-turn [`Usage`]. Returns `Ok(None)` for
    /// providers without a subscription usage surface — fetching is a
    /// best-effort side channel and must never block or fail a turn.
    async fn subscription_usage(&self) -> Result<Option<SubscriptionUsage>> {
        Ok(None)
    }

    /// The models the endpoint serves right now, which also tells whether
    /// it accepts the key. A provider with no model list says
    /// [`ModelListing::Unsupported`].
    async fn list_models(&self) -> ModelListing {
        ModelListing::Unsupported
    }

    /// What this provider's wire does with a
    /// [`JsonSchemaFormat`](ProviderRequest::response_format) on `model`.
    /// A caller that needs structured output asks before it builds the
    /// request, so it knows whether the prompt itself must still name the
    /// shape. The default says the wire cannot take it; the drivers that can
    /// enforce it override this.
    fn response_format_support(&self, model: &str) -> ResponseFormatSupport {
        let _ = model;
        ResponseFormatSupport::None
    }
}

/// What a provider's wire can do with a [`JsonSchemaFormat`] for a model.
///
/// The drivers decide per provider and model, and remember an endpoint's
/// `400` refusal for the provider's life, so the answer can change to
/// [`ResponseFormatSupport::None`] after a request was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResponseFormatSupport {
    /// The wire takes the schema and the endpoint enforces the shape, so the
    /// prompt need not describe it.
    Schema,
    /// The wire only forces JSON output, not a shape (the chat-completions
    /// `json_object` dialects): the schema is sent as a request for JSON and
    /// the prompt itself must still name the shape.
    JsonOnly,
    /// The wire cannot take the parameter.
    None,
}

/// A JSON schema the provider is asked to enforce on the model's reply, the
/// request's [`ProviderRequest::response_format`]. Each driver maps it onto
/// its own wire's structured-output parameter.
#[derive(Clone, Debug)]
pub struct JsonSchemaFormat {
    /// The schema's name, where the wire has one.
    pub name: String,
    pub schema: serde_json::Value,
    /// The wire refuses properties the schema leaves open. Sent where the
    /// wire has a strictness flag, ignored where it does not.
    pub strict: bool,
}

/// The result of asking a provider which models it serves.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ModelListing {
    /// The provider has no model list to ask for.
    Unsupported,
    /// The endpoint answered with its models (possibly none).
    Listed(ModelList),
    /// The endpoint rejected the credential (401 or 403).
    AuthRejected,
    /// The endpoint could not be asked or gave no usable answer: no
    /// credential, a network error, a timeout, a 5xx, a body that is not a
    /// model list. Nothing is known about the key.
    Unavailable,
}

/// The models a provider serves.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ModelList {
    pub slugs: Vec<String>,
    /// Context windows the endpoint states, by slug. Most endpoints state
    /// none.
    pub context_windows: std::collections::HashMap<String, u32>,
}

pub struct ChannelStream<T> {
    rx: tokio::sync::mpsc::UnboundedReceiver<T>,
}

impl<T> ChannelStream<T> {
    pub fn new(rx: tokio::sync::mpsc::UnboundedReceiver<T>) -> Self {
        Self { rx }
    }
}

impl<T> Stream for ChannelStream<T> {
    type Item = T;

    fn poll_next(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<T>> {
        self.rx.poll_recv(cx)
    }
}

#[derive(Clone, Debug, Default)]
pub struct ProviderRequest {
    pub model: String,
    pub system: Vec<SystemBlock>,
    pub messages: Vec<ProviderMessage>,
    pub tools: Vec<ToolDescriptor>,
    pub max_tokens: Option<u32>,
    pub temperature: Option<f32>,
    /// How hard the model should reason. Each driver maps it onto what its
    /// API and the requested model accept.
    pub reasoning_effort: ReasoningEffort,
    /// Opt-in Chat Completions spelling for the final, bounded level.
    /// The policy provider resolves this afresh for each target model.
    pub effort_name: Option<String>,
    /// How note messages render, where the driver has a choice. The session
    /// keeps it per model, so the same history always renders the same.
    pub note_render: NoteRender,
    /// The model takes `clear_at` on a system message, so a note message
    /// whose notes asked to be cleared renders with it.
    pub note_clear_at: bool,
    /// The bytes of every image block in `messages`, by hash. The history
    /// holds references, so whoever builds the request reads what the blocks
    /// name and a driver turns each into base64 here. A block with no entry
    /// is sent as a line of text.
    pub images: ImageBytes,
    /// The conversation this request belongs to, stable across its
    /// requests. A provider whose backend keys its prompt cache on the
    /// conversation sends it along; the others ignore it.
    pub session_id: Option<String>,
    /// What the user states for this request's provider and model, filled in
    /// by [`models::overrides::PolicyProvider`]. A field left open falls
    /// back to the driver's own, which is the global setting.
    pub transport: TransportLimits,
    /// A JSON schema the provider is asked to enforce on the reply. `None`
    /// on every ordinary request; the driver maps it onto its wire's
    /// structured-output parameter, or drops it when the endpoint cannot
    /// take it (see [`Provider::response_format_support`]).
    pub response_format: Option<JsonSchemaFormat>,
}

/// The bytes of the images a request carries, keyed by the hash an
/// [`ImageRef`](rb_schema::transcript::ImageRef) names them by. Cheap to
/// clone.
#[derive(Clone, Default)]
pub struct ImageBytes(std::sync::Arc<std::collections::HashMap<String, std::sync::Arc<Vec<u8>>>>);

impl ImageBytes {
    pub fn new(bytes: std::collections::HashMap<String, std::sync::Arc<Vec<u8>>>) -> Self {
        Self(std::sync::Arc::new(bytes))
    }

    pub fn get(&self, hash: &str) -> Option<&[u8]> {
        self.0.get(hash).map(|bytes| bytes.as_slice())
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl std::fmt::Debug for ImageBytes {
    // Never the bytes: a request is logged and asserted on.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "ImageBytes({} images)", self.0.len())
    }
}

#[derive(Clone, Debug)]
pub struct SystemBlock {
    pub text: String,
    /// True when this block ends a stable prefix: the text up to and
    /// including it is the same from request to request, so a provider with
    /// explicit prompt caching may put a cache breakpoint after it. Text
    /// that changes between requests must set this to false and come after
    /// every cached block, or it invalidates the cache behind it.
    pub cache: bool,
}

#[derive(Clone, Debug)]
pub struct ProviderMessage {
    pub role: Role,
    pub content: Vec<ContentBlock>,
}

#[derive(Clone, Debug)]
pub enum ProviderEvent {
    MessageStart,
    TextDelta {
        text: String,
    },
    ThinkingDelta {
        text: String,
    },
    /// A reasoning block is complete. Carries the whole block as it must be
    /// stored: `text` is its full readable text (the deltas joined, or the
    /// summary the API sent with the finished item), and `signature` and
    /// `replay` are the opaque parts the API needs back, unchanged, in later
    /// requests. Fires after the block's last `ThinkingDelta`, and also for
    /// blocks that streamed no text at all.
    ThinkingDone {
        text: String,
        signature: Option<String>,
        replay: Option<ReasoningReplay>,
    },
    ToolUseStart {
        id: String,
        name: String,
    },
    ToolUseDelta {
        id: String,
        partial_json: String,
    },
    ToolUseStop {
        id: String,
    },
    MessageStop {
        stop_reason: StopReason,
        usage: Option<Usage>,
    },
    /// The request failed for a transient reason before any content arrived
    /// and is about to be sent again. Emitted by [`RetryingProvider`] so the
    /// user can be told why the reply is late.
    Retry {
        /// Which retry this is, counting from 1.
        attempt: u32,
        max_retries: u32,
        /// How long the provider layer waits before sending again.
        delay: Duration,
        /// Why the previous attempt failed, in words for the user.
        reason: String,
        /// What kind of failure it was.
        cause: rb_schema::event::RetryCause,
        /// The HTTP status of the failed attempt, when it had one.
        status: Option<u16>,
    },
}

impl ProviderEvent {
    /// Whether the event carries model output. A request that fails before
    /// its first content event can be sent again without the user seeing
    /// anything twice.
    pub fn is_content(&self) -> bool {
        matches!(
            self,
            Self::TextDelta { .. }
                | Self::ThinkingDelta { .. }
                | Self::ThinkingDone { .. }
                | Self::ToolUseStart { .. }
                | Self::ToolUseDelta { .. }
                | Self::ToolUseStop { .. }
        )
    }
}

/// Output limit requested when neither the agent nor the config names one.
///
/// 64k is what the Anthropic documentation suggests for streaming requests.
/// The limit covers reasoning as well as the reply, so a small value cuts
/// answers short. It stays below what large models allow (128k and up)
/// because some APIs reject a request whose prompt plus `max_tokens` exceeds
/// the context window, and asking for the full maximum would shrink the
/// usable window by that much. `rb.opt.models.max_output_tokens` changes it.
pub const DEFAULT_MAX_OUTPUT_TOKENS: u32 = 64_000;

/// The output-token budget for one model, resolved by the daemon from the
/// model registry and the config. See
/// [`ModelCatalog::output_limit`](crate::models::merge::ModelCatalog::output_limit).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct OutputLimit {
    /// Limit to request when the agent definition sets none. `None` leaves
    /// the choice to the driver: omit the field where the API allows it, or
    /// fall back to [`DEFAULT_MAX_OUTPUT_TOKENS`] where the API requires
    /// one.
    pub default: Option<u32>,
    /// The model's documented maximum, when known. No request may exceed it.
    pub ceiling: Option<u32>,
}

impl OutputLimit {
    /// The `max_tokens` for a request. `requested` is the agent definition's
    /// own limit. It wins over the default but never over the ceiling.
    pub fn resolve(&self, requested: Option<u32>) -> Option<u32> {
        let limit = requested.or(self.default)?;
        Some(match self.ceiling {
            Some(ceiling) => limit.min(ceiling),
            None => limit,
        })
    }
}

/// Resolve a cache-creation token count, falling back to an estimate when
/// the provider did not report one. The flag is true for the estimate, so a
/// price list can tell it from a write the provider charged for.
///
/// OpenAI-style usage payloads (Codex `responses` and chat-completions)
/// sometimes omit a cache-write field. The estimate is then the uncached
/// part of the input: the provider's own `uncached_tokens` when it sends
/// one, else `input_tokens - cached` when a cache-read count is known.
pub(crate) fn cache_creation_or_uncached_remainder(
    reported: Option<u32>,
    uncached: Option<u32>,
    cache_read_tokens: Option<u32>,
    input_tokens: u32,
) -> (Option<u32>, bool) {
    if let Some(n) = reported {
        return (Some(n), false);
    }
    let estimate =
        uncached.or_else(|| cache_read_tokens.map(|cached| input_tokens.saturating_sub(cached)));
    (estimate, estimate.is_some())
}

/// Return the model list for `provider` from the resolved registry.
/// Returns an empty vec when the provider is not found.
pub fn available_models(provider: &str, providers: &[ProviderConfig]) -> Vec<String> {
    providers
        .iter()
        .find(|p| p.name == provider)
        .map(|p| p.models.clone())
        .unwrap_or_default()
}

/// Find the provider whose configured `models` list contains `model`.
/// Returns `Some(provider_name)` only when exactly one provider matches —
/// ambiguous matches return `None` so callers can require an explicit
/// provider override.
///
/// Only *registered* providers are considered (issue #82/#83): spawn
/// model-inference must never resolve to — and then construct — an
/// unregistered catalog provider.
pub fn provider_for_model(model: &str, providers: &[ProviderConfig]) -> Option<String> {
    let matches: Vec<String> = providers
        .iter()
        .filter(|p| p.registered)
        .filter(|p| p.models.iter().any(|m| m == model))
        .map(|p| p.name.clone())
        .collect();
    if matches.len() == 1 {
        Some(matches.into_iter().next().unwrap())
    } else {
        None
    }
}

/// Return (name, description) pairs for all configured providers.
pub fn available_providers(providers: &[ProviderConfig]) -> Vec<(String, String)> {
    providers
        .iter()
        .map(|p| (p.name.clone(), p.description()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::provider_for_model;
    use super::{OutputLimit, ProviderEvent, StopReason};
    use crate::config::{ProviderConfig, builtin_catalog};

    #[test]
    fn output_limit_resolves_request_then_default_under_the_ceiling() {
        let limit = OutputLimit {
            default: Some(32_000),
            ceiling: Some(64_000),
        };
        assert_eq!(limit.resolve(None), Some(32_000), "default applies");
        assert_eq!(limit.resolve(Some(8_192)), Some(8_192), "request wins");
        assert_eq!(
            limit.resolve(Some(48_000)),
            Some(48_000),
            "request may exceed the default"
        );
        assert_eq!(
            limit.resolve(Some(200_000)),
            Some(64_000),
            "never past the ceiling"
        );

        let unknown = OutputLimit::default();
        assert_eq!(unknown.resolve(None), None, "nothing to send");
        assert_eq!(
            unknown.resolve(Some(4_096)),
            Some(4_096),
            "no ceiling to apply"
        );
    }

    #[test]
    fn only_model_output_counts_as_content() {
        let content = [
            ProviderEvent::TextDelta { text: "a".into() },
            ProviderEvent::ThinkingDelta { text: "a".into() },
            ProviderEvent::ThinkingDone {
                text: "a".into(),
                signature: Some("s".into()),
                replay: None,
            },
            ProviderEvent::ToolUseStart {
                id: "1".into(),
                name: "t".into(),
            },
            ProviderEvent::ToolUseDelta {
                id: "1".into(),
                partial_json: "{".into(),
            },
            ProviderEvent::ToolUseStop { id: "1".into() },
        ];
        assert!(content.iter().all(ProviderEvent::is_content));

        let not_content = [
            ProviderEvent::MessageStart,
            ProviderEvent::MessageStop {
                stop_reason: StopReason::EndTurn,
                usage: None,
            },
            ProviderEvent::Retry {
                attempt: 1,
                max_retries: 3,
                delay: std::time::Duration::from_secs(1),
                reason: "busy".into(),
                cause: rb_schema::event::RetryCause::Server,
                status: Some(503),
            },
        ];
        assert!(!not_content.iter().any(ProviderEvent::is_content));
    }

    /// Resolve the provider registry once for the lookup tests, with every
    /// built-in marked registered (model-inference only considers registered
    /// providers, issue #82/#83).
    fn test_registry() -> Vec<ProviderConfig> {
        let mut providers = builtin_catalog();
        for p in &mut providers {
            p.registered = true;
        }
        providers
    }

    #[test]
    fn a_model_maps_to_the_registered_provider_that_lists_it() {
        let registered = test_registry();
        // Same catalog, but nothing registered: model-inference must not
        // resolve to (and thus never construct) an unregistered provider.
        let unregistered = builtin_catalog();
        for (label, model, providers, expected) in [
            // Listed under "zai" in the built-in defaults.
            ("glm-5 registered", "glm-5", &registered, Some("zai")),
            (
                "claude-opus-4-7 registered",
                "claude-opus-4-7",
                &registered,
                Some("anthropic"),
            ),
            (
                "unknown model registered",
                "nonexistent-model-xyz",
                &registered,
                None,
            ),
            ("glm-5 unregistered", "glm-5", &unregistered, None),
        ] {
            assert_eq!(
                provider_for_model(model, providers).as_deref(),
                expected,
                "{label}"
            );
        }
    }
}
