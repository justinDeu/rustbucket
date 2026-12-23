//! Provider kinds: how a provider entry becomes a driver.
//!
//! An entry's `kind` names a [`ProviderFactory`]. The three built-in drivers
//! and the `fake` kind ([`crate::fake`]) register the way another would,
//! through [`ProviderKinds::register`]. A host that talks to a vendor of its
//! own implements the factory, registers it and writes `kind = "<its key>"`
//! in a provider entry. Nothing in the engine matches on a kind.

use crate::anthropic::AnthropicProvider;
use crate::config::{ProviderConfig, ProviderKind};
use crate::credential::{Availability, CredentialSource};
use crate::error::{ProviderError, ProviderErrorKind};
use crate::openai::OpenAiProvider;
use crate::openai_compat::OpenAiCompatProvider;
use crate::tls::ClientTls;
use crate::{Provider, RetryPolicy, StreamOptions, build_retrying_client};
use rb_schema::registry::{Grant, Layer, Layered, Origin, RegistryError, Replace};
use reqwest_middleware::ClientWithMiddleware;
use std::path::PathBuf;
use std::sync::Arc;

/// How a driver talks HTTP.
#[derive(Clone, Debug, Default)]
pub struct HttpOptions {
    /// Idle timeout of a model stream.
    pub stream: StreamOptions,
    /// Transient failures sent again before the error is reported. Zero
    /// disables retrying, for model requests and for the small requests
    /// (model lists, usage) alike.
    pub max_retries: u32,
    pub max_retry_delay_secs: Option<u64>,
    /// The provider's client certificate and extra CA. [`ProviderKinds::build`]
    /// sets it from the entry's `tls`.
    pub tls: Arc<ClientTls>,
}

impl HttpOptions {
    /// The client for model streams. It has no retry middleware:
    /// [`RetryingProvider`] retries those.
    pub fn streaming_client(&self) -> reqwest::Client {
        crate::transport::streaming_client(&self.tls)
    }

    /// The client for small requests, with retries.
    pub fn retrying_client(&self) -> ClientWithMiddleware {
        build_retrying_client(self.max_retries, self.max_retry_delay_secs, &self.tls)
    }

    pub fn retry_policy(&self) -> RetryPolicy {
        RetryPolicy {
            delay_cap: self
                .max_retry_delay_secs
                .map(std::time::Duration::from_secs),
            ..RetryPolicy::new(self.max_retries)
        }
    }
}

/// Builds the driver for one kind of provider entry.
pub trait ProviderFactory: Send + Sync {
    /// The key entries name in `kind`.
    fn kind(&self) -> &str;

    /// The driver for `spec`. `spec.default_model` is the model the session
    /// uses, already resolved by the caller. `creds` is the entry's
    /// credential source, which the driver asks for each request.
    fn build(
        &self,
        spec: &ProviderConfig,
        creds: Arc<dyn CredentialSource>,
        http: &HttpOptions,
    ) -> Result<Arc<dyn Provider>, ProviderError>;

    /// Whether a model-list request doubles as a check of the key, so a
    /// picker can show the key as verified or rejected.
    fn probes_key(&self) -> bool {
        false
    }
}

/// The registered factories by kind.
#[derive(Clone)]
pub struct ProviderKinds {
    factories: Layered<Arc<dyn ProviderFactory>>,
}

impl ProviderKinds {
    /// No kinds at all.
    pub fn empty() -> Self {
        Self {
            factories: Layered::new(),
        }
    }

    /// The three built-in drivers and the fake. The Codex driver reads the model list it
    /// last fetched from nowhere: use [`ProviderKinds::builtin_in`] to give
    /// it the cache dir that holds that cache.
    pub fn builtin() -> Self {
        Self::builtin_with(None)
    }

    /// The three built-in drivers and the fake, with the Codex driver reading the served
    /// model list cached in `cache_dir`.
    pub fn builtin_in(cache_dir: impl Into<PathBuf>) -> Self {
        Self::builtin_with(Some(cache_dir.into()))
    }

    fn builtin_with(cache_dir: Option<PathBuf>) -> Self {
        let mut kinds = Self::empty();
        let builtin: [Arc<dyn ProviderFactory>; 4] = [
            Arc::new(OpenAiCompatFactory),
            Arc::new(OpenAiCodexFactory { cache_dir }),
            Arc::new(AnthropicFactory),
            Arc::new(FakeFactory),
        ];
        for factory in builtin {
            kinds
                .register_in(factory, Origin::new(Layer::Builtin), Replace::No)
                .expect("the built-in kinds are distinct");
        }
        kinds
    }

    /// Register a kind of a host. A key already taken, by a built-in
    /// included, is an error: use [`ProviderKinds::register_in`] with
    /// [`Replace::Yes`] to take its place.
    pub fn register(&mut self, factory: Arc<dyn ProviderFactory>) -> Result<(), RegistryError> {
        self.register_in(factory, Origin::new(Layer::User), Replace::No)
    }

    pub fn register_in(
        &mut self,
        factory: Arc<dyn ProviderFactory>,
        origin: Origin,
        replace: Replace,
    ) -> Result<(), RegistryError> {
        let key = factory.kind().to_string();
        self.factories
            .register(&key, factory, origin, replace, Grant::Owner)
    }

    pub fn get(&self, kind: &ProviderKind) -> Option<&Arc<dyn ProviderFactory>> {
        self.factories.get(kind.as_str())
    }

    /// The registered keys, sorted.
    pub fn kinds(&self) -> Vec<String> {
        self.factories
            .iter()
            .map(|(name, _, _)| name.to_string())
            .collect()
    }

    /// The driver for `spec`, with no retry layer around it.
    pub fn build(
        &self,
        spec: &ProviderConfig,
        creds: Arc<dyn CredentialSource>,
        http: &HttpOptions,
    ) -> Result<Arc<dyn Provider>, ProviderError> {
        let Some(factory) = self.get(&spec.kind) else {
            return Err(ProviderError::new(
                ProviderErrorKind::Fatal,
                format!(
                    "provider '{}' has kind '{}', which nothing builds. Known kinds: {}.",
                    spec.name,
                    spec.kind,
                    self.kinds().join(", ")
                ),
            ));
        };
        let http = HttpOptions {
            tls: Arc::new(ClientTls::load(&spec.name, &spec.tls)?),
            ..http.clone()
        };
        factory.build(spec, creds, &http)
    }

    /// Whether `kind` verifies a key by listing models.
    pub fn probes_key(&self, kind: &ProviderKind) -> bool {
        self.get(kind).is_some_and(|factory| factory.probes_key())
    }
}

impl std::fmt::Debug for ProviderKinds {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("ProviderKinds").field(&self.kinds()).finish()
    }
}

/// Fail early when the entry's credential source holds nothing, so a missing
/// key is reported when the provider is chosen and not on the first request.
pub(crate) fn require_credential(
    spec: &ProviderConfig,
    creds: &dyn CredentialSource,
) -> Result<(), ProviderError> {
    match creds.availability() {
        Availability::Missing(hint) => Err(ProviderError::new(
            ProviderErrorKind::Fatal,
            format!("provider '{}': {hint}", spec.name),
        )),
        Availability::Available | Availability::NotNeeded => Ok(()),
    }
}

struct OpenAiCompatFactory;

impl ProviderFactory for OpenAiCompatFactory {
    fn kind(&self) -> &str {
        ProviderKind::OPENAI_COMPAT_KEY
    }

    fn build(
        &self,
        spec: &ProviderConfig,
        creds: Arc<dyn CredentialSource>,
        http: &HttpOptions,
    ) -> Result<Arc<dyn Provider>, ProviderError> {
        let base_url = spec.base_url.clone().ok_or_else(|| {
            ProviderError::new(
                ProviderErrorKind::Fatal,
                format!("provider '{}' missing base_url", spec.name),
            )
        })?;
        require_credential(spec, creds.as_ref())?;
        Ok(Arc::new(OpenAiCompatProvider::new(
            base_url,
            spec.default_model.clone(),
            creds,
            spec.headers.clone(),
            http,
        )))
    }

    fn probes_key(&self) -> bool {
        true
    }
}

struct OpenAiCodexFactory {
    cache_dir: Option<PathBuf>,
}

impl ProviderFactory for OpenAiCodexFactory {
    fn kind(&self) -> &str {
        ProviderKind::OPENAI_CODEX_KEY
    }

    fn build(
        &self,
        spec: &ProviderConfig,
        creds: Arc<dyn CredentialSource>,
        http: &HttpOptions,
    ) -> Result<Arc<dyn Provider>, ProviderError> {
        // Not signed in is no reason to refuse the provider: the sign-in
        // comes from /providers and the first request asks for it.
        Ok(Arc::new(OpenAiProvider::new(
            spec.name.clone(),
            spec.base_url.as_deref(),
            self.cache_dir.clone(),
            creds,
            spec.headers.clone(),
            http,
        )))
    }
}

struct AnthropicFactory;

impl ProviderFactory for AnthropicFactory {
    fn kind(&self) -> &str {
        ProviderKind::ANTHROPIC_KEY
    }

    fn build(
        &self,
        spec: &ProviderConfig,
        creds: Arc<dyn CredentialSource>,
        http: &HttpOptions,
    ) -> Result<Arc<dyn Provider>, ProviderError> {
        require_credential(spec, creds.as_ref())?;
        Ok(Arc::new(AnthropicProvider::new(
            spec.base_url.as_deref(),
            &spec.default_model,
            creds,
            spec.headers.clone(),
            http,
        )))
    }
}

/// Canned replies and scheduled failures, for reproducing retries
/// ([`crate::fake`]).
struct FakeFactory;

impl ProviderFactory for FakeFactory {
    fn kind(&self) -> &str {
        crate::fake::KIND
    }

    fn build(
        &self,
        spec: &ProviderConfig,
        _creds: Arc<dyn CredentialSource>,
        _http: &HttpOptions,
    ) -> Result<Arc<dyn Provider>, ProviderError> {
        Ok(Arc::new(crate::fake::FakeProvider::new(spec)?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::credential::{EnvKey, NoCredential, StaticKey};
    use crate::testing::ScriptedProvider;

    fn spec(kind: ProviderKind) -> ProviderConfig {
        ProviderConfig {
            name: "mine".into(),
            kind,
            base_url: Some("http://127.0.0.1:1/v1".into()),
            auth: Default::default(),
            default_model: "m".into(),
            models: vec![],
            registered: true,
            source: Default::default(),
            registry_filter: None,
            billing: Default::default(),
            headers: Default::default(),
            auth_base_url: None,
            tls: Default::default(),
            options: Default::default(),
            max_concurrent_requests: None,
            model_overrides: Default::default(),
            transport: Default::default(),
        }
    }

    struct Fourth;

    impl ProviderFactory for Fourth {
        fn kind(&self) -> &str {
            "fourth"
        }

        fn build(
            &self,
            _: &ProviderConfig,
            _: Arc<dyn CredentialSource>,
            _: &HttpOptions,
        ) -> Result<Arc<dyn Provider>, ProviderError> {
            Ok(ScriptedProvider::streams(vec![vec![]]))
        }
    }

    #[test]
    fn the_builtin_kinds_are_the_three_drivers_and_the_fake() {
        assert_eq!(
            ProviderKinds::builtin().kinds(),
            ["anthropic", "fake", "openai-codex", "openai-compat"]
        );
    }

    #[test]
    fn a_fourth_kind_registers_beside_the_builtin_ones() {
        let mut kinds = ProviderKinds::builtin();
        kinds.register(Arc::new(Fourth)).unwrap();
        assert_eq!(kinds.kinds().len(), 5);
        let provider = kinds.build(
            &spec(ProviderKind::parse("fourth").unwrap()),
            Arc::new(NoCredential),
            &HttpOptions::default(),
        );
        assert!(provider.is_ok());
    }

    #[test]
    fn a_kind_taken_twice_is_refused() {
        let mut kinds = ProviderKinds::builtin();
        kinds.register(Arc::new(Fourth)).unwrap();
        assert!(kinds.register(Arc::new(Fourth)).is_err());
    }

    #[test]
    fn an_unknown_kind_names_the_known_ones() {
        let error = ProviderKinds::builtin()
            .build(
                &spec(ProviderKind::parse("nope").unwrap()),
                Arc::new(NoCredential),
                &HttpOptions::default(),
            )
            .err()
            .expect("no factory for the kind");
        assert!(error.message.contains("nope"), "{error}");
        assert!(error.message.contains("openai-compat"), "{error}");
    }

    #[test]
    fn a_missing_key_fails_the_build_not_the_first_request() {
        let kinds = ProviderKinds::builtin();
        let mut entry = spec(ProviderKind::ANTHROPIC);
        entry.auth = crate::config::AuthMethod::env("RB_TEST_KIND_KEY_NEVER_SET");
        let creds = Arc::new(EnvKey::new("RB_TEST_KIND_KEY_NEVER_SET", None));
        let error = kinds
            .build(&entry, creds, &HttpOptions::default())
            .err()
            .expect("the variable is unset");
        assert!(
            error.message.contains("RB_TEST_KIND_KEY_NEVER_SET"),
            "{error}"
        );

        // The same entry with a key builds.
        let ok = kinds.build(
            &entry,
            Arc::new(StaticKey::new("k")),
            &HttpOptions::default(),
        );
        assert!(ok.is_ok());
    }

    #[test]
    fn a_chat_entry_needs_a_base_url() {
        let mut entry = spec(ProviderKind::OPENAI_COMPAT);
        entry.base_url = None;
        let error = ProviderKinds::builtin()
            .build(&entry, Arc::new(NoCredential), &HttpOptions::default())
            .err()
            .expect("no base_url");
        assert!(error.message.contains("missing base_url"));
    }
}
