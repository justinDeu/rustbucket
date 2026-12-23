//! Where a provider's credential comes from.
//!
//! Every provider entry gets one [`CredentialSource`]. A driver asks it for
//! the [`Credential`] of each request, and after a `401` asks it to
//! [`refresh`](CredentialSource::refresh) and sends the request once more.
//! The sources are a static key, an environment variable, a stored key, an
//! OAuth profile that refreshes its token, a function, a helper command, and
//! none. None sends no credential at all, for a gateway or a local proxy that
//! attaches its own.
//!
//! A secret never leaves a [`Secret`] except to be written into a request
//! header. `Debug` prints `<redacted>`, errors carry no secret and a helper
//! command's output is never logged.

use crate::config::{AuthMethod, KeyFunction, ProviderConfig, ProviderKind};
use crate::error::{ProviderError, ProviderErrorKind};
use crate::kinds::HttpOptions;
use crate::transport::{self, StreamOptions};
use async_trait::async_trait;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use std::fmt::Debug;
use std::sync::Arc;
use std::time::{Duration, Instant};

pub use crate::auth::{
    FileOAuthStore, OAuthCredential, OAuthEndpoints, OAuthProfile, OAuthRecord, OAuthStore,
};

/// A key or token. Not printable and not serializable on purpose.
#[derive(Clone, PartialEq, Eq)]
pub struct Secret(String);

impl Secret {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// The text, for a request header and nothing else.
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Secret(<redacted>)")
    }
}

/// What one request carries.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Credential {
    /// Nothing. The request goes out without an auth header.
    None,
    /// An API key.
    ApiKey(Secret),
    /// A bearer token, with the account it belongs to when the vendor has
    /// such a thing.
    Bearer {
        token: Secret,
        account_id: Option<String>,
    },
}

impl Credential {
    /// The key or token, whichever the credential holds.
    pub fn secret(&self) -> Option<&Secret> {
        match self {
            Credential::None => None,
            Credential::ApiKey(key) => Some(key),
            Credential::Bearer { token, .. } => Some(token),
        }
    }
}

/// Why a credential could not be had. The message names the source and
/// never a secret.
#[derive(Clone, Debug)]
pub struct CredentialError {
    /// The source is configured but holds nothing yet: an unset variable, a
    /// missing sign-in. The user can fix it by providing the credential.
    pub missing: bool,
    pub message: String,
}

impl CredentialError {
    pub fn missing(message: impl Into<String>) -> Self {
        Self {
            missing: true,
            message: message.into(),
        }
    }

    pub fn failed(message: impl Into<String>) -> Self {
        Self {
            missing: false,
            message: message.into(),
        }
    }
}

impl std::fmt::Display for CredentialError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for CredentialError {}

impl From<CredentialError> for ProviderError {
    fn from(error: CredentialError) -> Self {
        ProviderError::new(ProviderErrorKind::Auth, error.message)
    }
}

/// What a source can say without running anything or touching the network.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Availability {
    /// A credential is there, or the source can produce one when asked.
    Available,
    /// The source is configured and holds nothing. The text says what to do.
    Missing(String),
    /// The provider takes no credential.
    NotNeeded,
}

impl Availability {
    /// Whether a credential is there, for a status display. A provider
    /// that needs none counts as not present.
    pub fn is_available(&self) -> bool {
        matches!(self, Availability::Available)
    }
}

#[async_trait]
pub trait CredentialSource: Send + Sync + Debug {
    /// Whether a credential exists. Cheap, no side effects: a helper command
    /// is not run and a token is not refreshed.
    fn availability(&self) -> Availability {
        Availability::Available
    }

    /// The credential for the next request.
    async fn credential(&self) -> Result<Credential, CredentialError>;

    /// The endpoint rejected `rejected`, the credential the failing request
    /// carried. Get a new one if the source can. `Ok(true)` means the next
    /// call returns something other than `rejected` and the request is worth
    /// sending again. A source that already holds a newer credential, because
    /// another request met the same rejection first, says so without fetching
    /// again.
    async fn refresh(&self, rejected: &Credential) -> Result<bool, CredentialError> {
        let _ = rejected;
        Ok(false)
    }
}

/// A key the host holds itself.
#[derive(Debug)]
pub struct StaticKey(Secret);

impl StaticKey {
    pub fn new(key: impl Into<String>) -> Self {
        Self(Secret::new(key))
    }
}

#[async_trait]
impl CredentialSource for StaticKey {
    async fn credential(&self) -> Result<Credential, CredentialError> {
        Ok(Credential::ApiKey(self.0.clone()))
    }
}

/// No credential. The request carries no auth header.
#[derive(Debug)]
pub struct NoCredential;

#[async_trait]
impl CredentialSource for NoCredential {
    fn availability(&self) -> Availability {
        Availability::NotNeeded
    }

    async fn credential(&self) -> Result<Credential, CredentialError> {
        Ok(Credential::None)
    }
}

/// A key read from an environment variable each time it is needed, so a
/// changed value is picked up. `fallback` is the value when the variable is
/// unset or empty.
#[derive(Debug)]
pub struct EnvKey {
    var: String,
    fallback: Option<Secret>,
}

impl EnvKey {
    pub fn new(var: impl Into<String>, fallback: Option<Secret>) -> Self {
        Self {
            var: var.into(),
            fallback,
        }
    }

    fn read(&self) -> Option<Secret> {
        std::env::var(&self.var)
            .ok()
            .filter(|value| !value.is_empty())
            .map(Secret::new)
            .or_else(|| self.fallback.clone())
    }

    fn missing(&self) -> CredentialError {
        CredentialError::missing(format!(
            "API key not set. Set the '{}' environment variable.",
            self.var
        ))
    }
}

#[async_trait]
impl CredentialSource for EnvKey {
    fn availability(&self) -> Availability {
        match self.read() {
            Some(_) => Availability::Available,
            None => Availability::Missing(self.missing().message),
        }
    }

    async fn credential(&self) -> Result<Credential, CredentialError> {
        self.read()
            .map(Credential::ApiKey)
            .ok_or_else(|| self.missing())
    }
}

/// How long a key function or a helper command may run.
pub const KEY_BUDGET: Duration = Duration::from_secs(10);

/// Where a [`CachedKey`] gets a key from.
#[derive(Debug)]
enum Fetcher {
    Command { argv: Vec<String> },
    Function { call: KeyFunction, budget: Duration },
}

impl Fetcher {
    async fn fetch(&self) -> Result<Secret, CredentialError> {
        let key = match self {
            Fetcher::Command { argv } => run_command(argv).await?,
            Fetcher::Function { call, budget } => run_function(call, *budget).await?,
        };
        Ok(Secret::new(key))
    }
}

/// Run a helper command. Stdout is the key and stderr is discarded. Neither
/// is logged, and an error names the program and its exit status only.
///
/// The command is spawned here and not through the engine's `Exec`
/// (`rb_tools::exec`), because this crate does not link `rb-tools`. A host
/// that wants a sandbox to cover credential commands needs a runner passed
/// in here: this is the one place to route it.
async fn run_command(argv: &[String]) -> Result<String, CredentialError> {
    let name = argv.first().map(String::as_str).unwrap_or_default();
    if name.is_empty() {
        return Err(CredentialError::failed(
            "the credential command has no program to run",
        ));
    }
    let mut command = tokio::process::Command::new(name);
    command
        .args(&argv[1..])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    let output = tokio::time::timeout(KEY_BUDGET, command.output())
        .await
        .map_err(|_| {
            CredentialError::failed(format!(
                "the credential command '{name}' did not finish within {}s",
                KEY_BUDGET.as_secs()
            ))
        })?
        .map_err(|error| {
            CredentialError::failed(format!(
                "the credential command '{name}' could not run: {}",
                error.kind()
            ))
        })?;
    if !output.status.success() {
        return Err(CredentialError::failed(format!(
            "the credential command '{name}' failed ({})",
            output.status
        )));
    }
    let key = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if key.is_empty() {
        return Err(CredentialError::failed(format!(
            "the credential command '{name}' printed nothing"
        )));
    }
    Ok(key)
}

/// Run a key function off the async runtime, as it may block. The budget
/// covers a function that never returns too, which the function's own host
/// cannot always interrupt: the caller stops waiting, and the thread is left
/// to finish.
async fn run_function(call: &KeyFunction, budget: Duration) -> Result<String, CredentialError> {
    let call = call.clone();
    let task = tokio::task::spawn_blocking(move || call.call());
    let key = tokio::time::timeout(budget, task)
        .await
        .map_err(|_| {
            CredentialError::failed(format!(
                "the credential function did not finish within {budget:?}"
            ))
        })?
        .map_err(|_| CredentialError::failed("the credential function panicked"))?
        .map_err(CredentialError::failed)?;
    let key = key.trim().to_string();
    if key.is_empty() {
        return Err(CredentialError::failed(
            "the credential function returned nothing",
        ));
    }
    Ok(key)
}

/// A key fetched when it is needed and reused for `cache`. A rejection makes
/// the next call fetch again, which is how a key that rotated gets picked
/// up. Concurrent callers wait for the one fetch.
#[derive(Debug)]
struct CachedKey {
    fetcher: Fetcher,
    cache: Duration,
    state: tokio::sync::Mutex<Option<(Secret, Instant)>>,
}

impl CachedKey {
    fn new(fetcher: Fetcher, cache: Duration) -> Self {
        Self {
            fetcher,
            cache,
            state: tokio::sync::Mutex::new(None),
        }
    }

    async fn credential(&self) -> Result<Credential, CredentialError> {
        let mut state = self.state.lock().await;
        if let Some((key, at)) = state.as_ref()
            && at.elapsed() < self.cache
        {
            return Ok(Credential::ApiKey(key.clone()));
        }
        let key = self.fetcher.fetch().await?;
        *state = Some((key.clone(), Instant::now()));
        Ok(Credential::ApiKey(key))
    }

    async fn refresh(&self, rejected: &Credential) -> Result<bool, CredentialError> {
        let mut state = self.state.lock().await;
        // Another request met the same 401 and fetched while this one waited
        // for the lock. Its key is the new one.
        if let Some((held, _)) = state.as_ref()
            && Some(held) != rejected.secret()
        {
            return Ok(true);
        }
        state.take();
        let key = self.fetcher.fetch().await?;
        let changed = Some(&key) != rejected.secret();
        *state = Some((key, Instant::now()));
        Ok(changed)
    }
}

/// A key produced by a function.
///
/// The function runs when a key is first needed, never when the provider is
/// declared, and again after the endpoint rejected the key. It runs under a
/// [`KEY_BUDGET`] and may wait, as a Lua function that reads a password
/// store does.
#[derive(Debug)]
pub struct FunctionKey(CachedKey);

impl FunctionKey {
    pub fn new(call: KeyFunction) -> Self {
        Self::with_budget(call, KEY_BUDGET)
    }

    pub fn with_budget(call: KeyFunction, budget: Duration) -> Self {
        Self(CachedKey::new(
            Fetcher::Function { call, budget },
            Duration::MAX,
        ))
    }
}

#[async_trait]
impl CredentialSource for FunctionKey {
    async fn credential(&self) -> Result<Credential, CredentialError> {
        self.0.credential().await
    }

    async fn refresh(&self, rejected: &Credential) -> Result<bool, CredentialError> {
        self.0.refresh(rejected).await
    }
}

/// A key printed by a helper command.
///
/// The command runs once, and its output is reused for `cache` (zero runs
/// it for every request). A `401` makes the next call run it again. Stdout
/// is the key, stderr is discarded, and neither is logged.
#[derive(Debug)]
pub struct CommandKey(CachedKey);

impl CommandKey {
    pub fn new(argv: Vec<String>, cache: Duration) -> Self {
        Self(CachedKey::new(Fetcher::Command { argv }, cache))
    }
}

#[async_trait]
impl CredentialSource for CommandKey {
    async fn credential(&self) -> Result<Credential, CredentialError> {
        self.0.credential().await
    }

    async fn refresh(&self, rejected: &Credential) -> Result<bool, CredentialError> {
        self.0.refresh(rejected).await
    }
}

/// What turning a provider entry into a source needs besides the entry.
#[derive(Clone, Debug)]
pub struct CredentialContext {
    /// Where OAuth records live.
    pub oauth_store: Arc<dyn OAuthStore>,
    /// Values for environment variables the process does not set, as
    /// `(variable, value)`. An entry whose auth reads one of these variables
    /// falls back to the value.
    pub env_defaults: Vec<(String, Secret)>,
}

/// The sources built so far, by provider entry. A provider is built again on
/// every model switch and for every model list, and a helper command or a
/// token refresh should not run again each time. Entries with the same auth
/// share a source, and an entry whose auth changed gets a new one.
#[derive(Default)]
pub struct CredentialCache {
    sources: std::sync::Mutex<std::collections::HashMap<String, CachedSource>>,
}

/// A source and the fingerprint of the auth it was built for.
type CachedSource = (u64, Arc<dyn CredentialSource>);

impl CredentialCache {
    pub fn new() -> Self {
        Self::default()
    }

    /// The source for `cfg`, the one built before when its auth is the same.
    pub fn source(
        &self,
        cfg: &ProviderConfig,
        ctx: &CredentialContext,
        http: &HttpOptions,
    ) -> Arc<dyn CredentialSource> {
        let fingerprint = auth_fingerprint(cfg, ctx);
        let mut sources = self.sources.lock().expect("credential cache lock");
        if let Some((known, source)) = sources.get(&cfg.name)
            && *known == fingerprint
        {
            return source.clone();
        }
        let source = credential_source(cfg, ctx, http);
        sources.insert(cfg.name.clone(), (fingerprint, source.clone()));
        source
    }
}

impl Debug for CredentialCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("CredentialCache")
    }
}

/// A hash of everything that decides which source `cfg` gets and what it
/// holds, secrets included. The hash is not kept anywhere but here.
fn auth_fingerprint(cfg: &ProviderConfig, ctx: &CredentialContext) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    cfg.kind.hash(&mut hasher);
    cfg.auth_base_url.hash(&mut hasher);
    match &cfg.auth {
        AuthMethod::Env { var } => {
            ("env", var).hash(&mut hasher);
            for (name, value) in &ctx.env_defaults {
                if name == var {
                    value.expose().hash(&mut hasher);
                }
            }
        }
        AuthMethod::Stored { resolved } => ("stored", resolved).hash(&mut hasher),
        AuthMethod::Function { call } => {
            ("function", call.as_ref().map(KeyFunction::id)).hash(&mut hasher)
        }
        AuthMethod::Command { argv, cache_secs } => ("command", argv, cache_secs).hash(&mut hasher),
        AuthMethod::OAuth => "oauth".hash(&mut hasher),
        AuthMethod::None => "none".hash(&mut hasher),
    }
    hasher.finish()
}

/// The source for `cfg`'s `auth`. An entry with no auth method uses the
/// kind's own default: `openai-codex` signs in with OAuth, the others send
/// no credential.
pub fn credential_source(
    cfg: &ProviderConfig,
    ctx: &CredentialContext,
    http: &HttpOptions,
) -> Arc<dyn CredentialSource> {
    match &cfg.auth {
        AuthMethod::Env { var } => {
            let fallback = ctx
                .env_defaults
                .iter()
                .find(|(name, _)| name == var)
                .map(|(_, value)| value.clone());
            Arc::new(EnvKey::new(var.clone(), fallback))
        }
        AuthMethod::Stored { resolved } => match resolved {
            Some(key) => Arc::new(StaticKey::new(key.clone())),
            None => Arc::new(MissingKey(format!(
                "no stored key for provider '{}'. Open /providers to enter one.",
                cfg.name
            ))),
        },
        AuthMethod::Function { call } => match call {
            Some(call) => Arc::new(FunctionKey::new(call.clone())),
            // A function is not data. Only init.lua can supply one.
            None => Arc::new(MissingKey(format!(
                "provider '{}' takes its key from a function, which only init.lua can declare.",
                cfg.name
            ))),
        },
        AuthMethod::Command { argv, cache_secs } => Arc::new(CommandKey::new(
            argv.clone(),
            Duration::from_secs(*cache_secs),
        )),
        AuthMethod::OAuth if cfg.kind == ProviderKind::OPENAI_CODEX => oauth_source(cfg, ctx, http),
        // The only OAuth sign-in there is belongs to OpenAI. Its token must
        // not go to another vendor, and no Claude login exists.
        AuthMethod::OAuth => Arc::new(MissingKey(format!(
            "provider '{}': OAuth sign-in is not available for kind '{}'. Use an API key.",
            cfg.name, cfg.kind
        ))),
        AuthMethod::None if cfg.kind == ProviderKind::OPENAI_CODEX => oauth_source(cfg, ctx, http),
        AuthMethod::None => Arc::new(NoCredential),
    }
}

fn oauth_source(
    cfg: &ProviderConfig,
    ctx: &CredentialContext,
    http: &HttpOptions,
) -> Arc<dyn CredentialSource> {
    let endpoints = OAuthEndpoints::openai(cfg.auth_base_url.as_deref());
    let profile = OAuthProfile::new(ctx.oauth_store.clone(), cfg.name.clone(), endpoints, http);
    Arc::new(OAuthCredential::new(Arc::new(profile)))
}

/// An entry that wants a key it has none of.
#[derive(Debug)]
struct MissingKey(String);

#[async_trait]
impl CredentialSource for MissingKey {
    fn availability(&self) -> Availability {
        Availability::Missing(self.0.clone())
    }

    async fn credential(&self) -> Result<Credential, CredentialError> {
        Err(CredentialError::missing(self.0.clone()))
    }
}

/// Send a request with `source`'s credential. `build` makes the request for
/// a credential. A `401` asks the source for a new credential and sends
/// once more when it has one.
pub(crate) async fn send_with_credential(
    provider: &str,
    source: &dyn CredentialSource,
    options: StreamOptions,
    build: impl Fn(&Credential) -> Result<reqwest::RequestBuilder, ProviderError>,
) -> Result<reqwest::Response, ProviderError> {
    let credential = source.credential().await?;
    let response = transport::send_request(provider, build(&credential)?, options).await?;
    if response.status() != reqwest::StatusCode::UNAUTHORIZED {
        return Ok(response);
    }
    match source.refresh(&credential).await {
        Ok(true) => {
            tracing::info!(
                provider,
                "the endpoint rejected the credential; sending again with a new one"
            );
            let credential = source.credential().await?;
            transport::send_request(provider, build(&credential)?, options).await
        }
        Ok(false) => Ok(response),
        Err(error) => {
            // The 401 itself is the better report. Say why no new credential came.
            tracing::warn!(provider, error = %error, "could not refresh the credential");
            Ok(response)
        }
    }
}

fn header_error(name: &str) -> ProviderError {
    ProviderError::new(
        ProviderErrorKind::Fatal,
        format!("the value of header '{name}' is not a valid header value"),
    )
}

/// Insert `name: value` into `headers`, replacing an earlier value.
pub(crate) fn put_header(
    headers: &mut HeaderMap,
    name: &str,
    value: &str,
    sensitive: bool,
) -> Result<(), ProviderError> {
    let name_parsed = HeaderName::from_bytes(name.as_bytes()).map_err(|_| {
        ProviderError::new(
            ProviderErrorKind::Fatal,
            format!("'{name}' is not a valid header name"),
        )
    })?;
    let mut value = HeaderValue::from_str(value).map_err(|_| header_error(name))?;
    value.set_sensitive(sensitive);
    headers.insert(name_parsed, value);
    Ok(())
}

/// The headers that carry `credential`, as the vendor expects them.
/// `api_key_header` is the header an API key travels in, `Authorization:
/// Bearer` when it is `None`. A bearer token always uses `Authorization`.
pub(crate) fn credential_headers(
    credential: &Credential,
    api_key_header: Option<&str>,
) -> Result<HeaderMap, ProviderError> {
    let mut headers = HeaderMap::new();
    match credential {
        Credential::None => {}
        Credential::ApiKey(key) => match api_key_header {
            Some(name) => put_header(&mut headers, name, key.expose(), true)?,
            None => put_header(
                &mut headers,
                "authorization",
                &format!("Bearer {}", key.expose()),
                true,
            )?,
        },
        Credential::Bearer { token, .. } => put_header(
            &mut headers,
            "authorization",
            &format!("Bearer {}", token.expose()),
            true,
        )?,
    }
    Ok(headers)
}

/// Add the entry's own headers, which win over the driver's.
pub(crate) fn add_extra_headers(
    headers: &mut HeaderMap,
    extra: &std::collections::BTreeMap<String, String>,
) -> Result<(), ProviderError> {
    for (name, value) in extra {
        put_header(headers, name, value, false)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A script that appends a line to `counter` and prints the next key
    /// from `keys`, one per run.
    fn helper(dir: &std::path::Path, keys: &[&str]) -> (Vec<String>, std::path::PathBuf) {
        let counter = dir.join("runs");
        let script = dir.join("helper.sh");
        let mut body = format!("#!/bin/sh\necho run >> {}\n", counter.display());
        body.push_str(&format!("n=$(wc -l < {})\ncase $n in\n", counter.display()));
        for (index, key) in keys.iter().enumerate() {
            body.push_str(&format!("{}) echo {key};;\n", index + 1));
        }
        body.push_str(&format!("*) echo {};;\nesac\n", keys.last().unwrap()));
        std::fs::write(&script, body).unwrap();
        // Run through sh: executing a file another test thread may still hold
        // open for writing through a forked fd fails with ETXTBSY.
        (
            vec!["/bin/sh".to_string(), script.display().to_string()],
            counter,
        )
    }

    fn runs(counter: &std::path::Path) -> usize {
        std::fs::read_to_string(counter)
            .map(|text| text.lines().count())
            .unwrap_or(0)
    }

    #[tokio::test]
    async fn a_helper_command_runs_once_per_refresh() {
        let dir = tempfile::tempdir().unwrap();
        let (argv, counter) = helper(dir.path(), &["key-one", "key-two"]);
        let source = CommandKey::new(argv, Duration::from_secs(300));

        for _ in 0..3 {
            let credential = source.credential().await.unwrap();
            assert_eq!(credential, Credential::ApiKey(Secret::new("key-one")));
        }
        assert_eq!(runs(&counter), 1, "three requests share one run");

        let rejected = source.credential().await.unwrap();
        assert!(
            source.refresh(&rejected).await.unwrap(),
            "a new key came back"
        );
        assert_eq!(runs(&counter), 2);
        let credential = source.credential().await.unwrap();
        assert_eq!(credential, Credential::ApiKey(Secret::new("key-two")));
        assert_eq!(runs(&counter), 2, "the refreshed key is cached too");
    }

    #[tokio::test]
    async fn a_refresh_that_returns_the_same_key_says_so() {
        let dir = tempfile::tempdir().unwrap();
        let (argv, _) = helper(dir.path(), &["same"]);
        let source = CommandKey::new(argv, Duration::from_secs(300));
        let rejected = source.credential().await.unwrap();
        assert!(
            !source.refresh(&rejected).await.unwrap(),
            "sending again is pointless"
        );
    }

    #[tokio::test]
    async fn a_zero_cache_runs_the_helper_for_every_request() {
        let dir = tempfile::tempdir().unwrap();
        let (argv, counter) = helper(dir.path(), &["k"]);
        let source = CommandKey::new(argv, Duration::ZERO);
        source.credential().await.unwrap();
        source.credential().await.unwrap();
        assert_eq!(runs(&counter), 2);
    }

    #[tokio::test]
    async fn concurrent_callers_share_one_helper_run() {
        let dir = tempfile::tempdir().unwrap();
        let (argv, counter) = helper(dir.path(), &["k"]);
        let source = Arc::new(CommandKey::new(argv, Duration::from_secs(300)));
        let calls: Vec<_> = (0..5)
            .map(|_| {
                let source = source.clone();
                tokio::spawn(async move { source.credential().await })
            })
            .collect();
        for call in calls {
            call.await.unwrap().unwrap();
        }
        assert_eq!(runs(&counter), 1);
    }

    #[tokio::test]
    async fn concurrent_rejections_of_one_key_run_the_helper_once() {
        let dir = tempfile::tempdir().unwrap();
        let (argv, counter) = helper(dir.path(), &["key-one", "key-two"]);
        let source = Arc::new(CommandKey::new(argv, Duration::from_secs(300)));
        let rejected = source.credential().await.unwrap();

        let calls: Vec<_> = (0..4)
            .map(|_| {
                let (source, rejected) = (source.clone(), rejected.clone());
                tokio::spawn(async move { source.refresh(&rejected).await })
            })
            .collect();
        for call in calls {
            assert!(call.await.unwrap().unwrap(), "every caller may send again");
        }
        assert_eq!(
            runs(&counter),
            2,
            "one run for the first key, one for four 401s"
        );
        assert_eq!(
            source.credential().await.unwrap(),
            Credential::ApiKey(Secret::new("key-two"))
        );
    }

    #[tokio::test]
    async fn a_function_key_is_kept_until_rejected_and_then_fetched_again() {
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = calls.clone();
        let source = FunctionKey::new(KeyFunction::new(move || {
            let n = counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
            Ok(format!("key-{n}\n"))
        }));
        let key = |n: usize| Credential::ApiKey(Secret::new(format!("key-{n}")));

        assert_eq!(source.credential().await.unwrap(), key(1));
        assert_eq!(source.credential().await.unwrap(), key(1));
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);

        assert!(source.refresh(&key(1)).await.unwrap());
        assert_eq!(source.credential().await.unwrap(), key(2));
        // A key the function keeps returning is not worth sending again.
        let same = FunctionKey::new(KeyFunction::new(|| Ok("same".into())));
        let first = same.credential().await.unwrap();
        assert!(!same.refresh(&first).await.unwrap());
    }

    #[tokio::test]
    async fn a_function_key_that_never_returns_is_cut_off_by_its_budget() {
        let (release, wait) = std::sync::mpsc::channel::<()>();
        let wait = std::sync::Mutex::new(wait);
        let source = FunctionKey::with_budget(
            KeyFunction::new(move || {
                // Stands for a function blocked on a prompt or a socket.
                let _ = wait.lock().unwrap().recv();
                Ok("late".into())
            }),
            Duration::from_millis(50),
        );
        let error = source.credential().await.unwrap_err();
        assert!(
            error.message.contains("did not finish within 50ms"),
            "{error}"
        );
        assert!(!error.missing);
        drop(release);

        let blank = FunctionKey::new(KeyFunction::new(|| Ok(" \n".into())));
        assert!(
            blank
                .credential()
                .await
                .unwrap_err()
                .message
                .contains("returned nothing")
        );
    }

    /// A server that accepts one key and answers 401 to the others, and
    /// remembers which keys it saw.
    async fn key_gate(accepts: &'static str) -> (String, Arc<std::sync::Mutex<Vec<String>>>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen_by_server = seen.clone();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let mut head = Vec::new();
                let mut buf = [0u8; 2048];
                while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                    match sock.read(&mut buf).await {
                        Ok(n) if n > 0 => head.extend_from_slice(&buf[..n]),
                        _ => break,
                    }
                }
                let head = String::from_utf8_lossy(&head).to_string();
                let auth = head
                    .lines()
                    .find(|line| line.to_ascii_lowercase().starts_with("authorization:"))
                    .and_then(|line| line.split_once(':'))
                    .map(|(_, value)| value.trim().to_string())
                    .unwrap_or_default();
                seen_by_server.lock().unwrap().push(auth.clone());
                let status = if auth == format!("Bearer {accepts}") {
                    "200 OK"
                } else {
                    "401 Unauthorized"
                };
                let reply =
                    format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                let _ = sock.write_all(reply.as_bytes()).await;
                let _ = sock.shutdown().await;
            }
        });
        (url, seen)
    }

    #[tokio::test]
    async fn a_401_is_answered_with_the_key_the_function_returns_next() {
        let (url, seen) = key_gate("key-2").await;
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = calls.clone();
        let source = FunctionKey::new(KeyFunction::new(move || {
            let n = counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
            Ok(format!("key-{n}"))
        }));
        let client = reqwest::Client::new();

        let response = send_with_credential("t", &source, StreamOptions::default(), |credential| {
            Ok(client
                .get(&url)
                .headers(credential_headers(credential, None)?))
        })
        .await
        .unwrap();

        assert_eq!(response.status(), reqwest::StatusCode::OK);
        assert_eq!(*seen.lock().unwrap(), ["Bearer key-1", "Bearer key-2"]);

        // The new key is kept: the next request sends it first.
        let response = send_with_credential("t", &source, StreamOptions::default(), |credential| {
            Ok(client
                .get(&url)
                .headers(credential_headers(credential, None)?))
        })
        .await
        .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        assert_eq!(seen.lock().unwrap().last().unwrap(), "Bearer key-2");
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    /// Collects what the tracing macros write, to prove the key is not in it.
    #[derive(Clone, Default)]
    struct LogSink(Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for LogSink {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for LogSink {
        type Writer = LogSink;

        fn make_writer(&'a self) -> LogSink {
            self.clone()
        }
    }

    #[tokio::test]
    async fn a_helper_key_never_reaches_a_log_or_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let secret = "sk-very-secret-helper-key";
        let (argv, _) = helper(dir.path(), &[secret]);
        let sink = LogSink::default();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::TRACE)
            .with_writer(sink.clone())
            .finish();
        let _guard = tracing::subscriber::set_default(subscriber);

        let source = CommandKey::new(argv.clone(), Duration::from_secs(300));
        let first = source.credential().await.unwrap();
        source.refresh(&first).await.unwrap();
        let shown = format!("{source:?} {:?}", source.credential().await.unwrap());

        // A failing helper that prints the key before it dies.
        let failing = dir.path().join("fail.sh");
        std::fs::write(
            &failing,
            format!("#!/bin/sh\necho {secret}\necho {secret} >&2\nexit 3\n"),
        )
        .unwrap();
        let error = CommandKey::new(
            vec!["/bin/sh".into(), failing.display().to_string()],
            Duration::ZERO,
        )
        .credential()
        .await
        .unwrap_err();

        let logged = String::from_utf8(sink.0.lock().unwrap().clone()).unwrap();
        for text in [&logged, &shown, &error.to_string()] {
            assert!(!text.contains(secret), "the key leaked into: {text}");
        }
    }

    #[tokio::test]
    async fn a_failing_or_silent_helper_is_an_error_not_an_empty_key() {
        let dir = tempfile::tempdir().unwrap();
        let silent = dir.path().join("silent.sh");
        std::fs::write(&silent, "#!/bin/sh\n").unwrap();
        let error = CommandKey::new(
            vec!["/bin/sh".into(), silent.display().to_string()],
            Duration::ZERO,
        )
        .credential()
        .await
        .unwrap_err();
        assert!(error.message.contains("printed nothing"), "{error}");

        let error = CommandKey::new(vec!["/nonexistent/helper".into()], Duration::ZERO)
            .credential()
            .await
            .unwrap_err();
        assert!(error.message.contains("could not run"), "{error}");
    }

    #[tokio::test]
    async fn env_and_static_and_function_and_none_sources() {
        let static_key = StaticKey::new("k");
        assert_eq!(
            static_key.credential().await.unwrap(),
            Credential::ApiKey(Secret::new("k"))
        );

        // A variable nothing sets is missing, with the variable named.
        let unset = EnvKey::new("RB_TEST_CREDENTIAL_NEVER_SET", None);
        let Availability::Missing(hint) = unset.availability() else {
            panic!("an unset variable is missing")
        };
        assert!(hint.contains("RB_TEST_CREDENTIAL_NEVER_SET"));
        assert!(unset.credential().await.unwrap_err().missing);

        // The fallback stands in for an unset variable.
        let fallback = EnvKey::new("RB_TEST_CREDENTIAL_NEVER_SET", Some(Secret::new("legacy")));
        assert!(fallback.availability().is_available());
        assert_eq!(
            fallback.credential().await.unwrap(),
            Credential::ApiKey(Secret::new("legacy"))
        );

        let function = FunctionKey::new(KeyFunction::new(|| Ok("from-fn".to_string())));
        assert_eq!(
            function.credential().await.unwrap(),
            Credential::ApiKey(Secret::new("from-fn"))
        );
        let failing = FunctionKey::new(KeyFunction::new(|| Err("vault is locked".to_string())));
        assert_eq!(
            failing.credential().await.unwrap_err().message,
            "vault is locked"
        );

        assert_eq!(NoCredential.credential().await.unwrap(), Credential::None);
        assert_eq!(NoCredential.availability(), Availability::NotNeeded);
    }

    #[test]
    fn a_secret_does_not_print() {
        let credential = Credential::Bearer {
            token: Secret::new("tok-123"),
            account_id: Some("acct".into()),
        };
        let shown = format!("{credential:?}");
        assert!(!shown.contains("tok-123"), "{shown}");
    }

    fn entry(name: &str, auth: AuthMethod) -> ProviderConfig {
        ProviderConfig {
            name: name.into(),
            kind: ProviderKind::OPENAI_COMPAT,
            base_url: None,
            auth,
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

    fn context() -> CredentialContext {
        CredentialContext {
            oauth_store: Arc::new(FileOAuthStore(crate::auth::AuthPaths {
                secrets_path: "/nonexistent/secrets.json".into(),
                login_lock_path: "/nonexistent/secrets.login.lock".into(),
            })),
            env_defaults: vec![],
        }
    }

    #[test]
    fn building_a_provider_again_reuses_its_source_until_the_auth_changes() {
        let cache = CredentialCache::new();
        let (ctx, http) = (context(), HttpOptions::default());
        let command = |arg: &str| AuthMethod::Command {
            argv: vec![arg.into()],
            cache_secs: 300,
        };

        let first = cache.source(&entry("p", command("a")), &ctx, &http);
        let again = cache.source(&entry("p", command("a")), &ctx, &http);
        assert!(
            Arc::ptr_eq(&first, &again),
            "the same entry shares a source"
        );

        let other_entry = cache.source(&entry("q", command("a")), &ctx, &http);
        assert!(!Arc::ptr_eq(&first, &other_entry), "entries do not share");

        let changed = cache.source(&entry("p", command("b")), &ctx, &http);
        assert!(
            !Arc::ptr_eq(&first, &changed),
            "a changed command is a new source"
        );

        let stored = |key: &str| AuthMethod::Stored {
            resolved: Some(key.into()),
        };
        let one = cache.source(&entry("s", stored("k1")), &ctx, &http);
        let two = cache.source(&entry("s", stored("k2")), &ctx, &http);
        assert!(
            !Arc::ptr_eq(&one, &two),
            "a replaced stored key is picked up"
        );
    }

    #[tokio::test]
    async fn an_entry_with_no_stored_key_says_how_to_enter_one() {
        let source = credential_source(
            &entry("p", AuthMethod::Stored { resolved: None }),
            &context(),
            &HttpOptions::default(),
        );
        let Availability::Missing(hint) = source.availability() else {
            panic!("no key is missing")
        };
        assert!(
            hint.contains("'p'") && hint.contains("/providers"),
            "{hint}"
        );
        assert!(source.credential().await.unwrap_err().missing);
    }

    #[tokio::test]
    async fn the_openai_sign_in_is_never_offered_to_another_kind() {
        let mut anthropic = entry("a", AuthMethod::OAuth);
        anthropic.kind = ProviderKind::ANTHROPIC;
        let source = credential_source(&anthropic, &context(), &HttpOptions::default());
        let Availability::Missing(hint) = source.availability() else {
            panic!("OAuth on an Anthropic entry has nothing to sign in to")
        };
        assert!(
            hint.contains("not available for kind 'anthropic'"),
            "{hint}"
        );
        assert!(source.credential().await.is_err());

        let mut codex = entry("c", AuthMethod::OAuth);
        codex.kind = ProviderKind::OPENAI_CODEX;
        let source = credential_source(&codex, &context(), &HttpOptions::default());
        // No record on disk: missing, but a sign-in the user can make.
        let Availability::Missing(hint) = source.availability() else {
            panic!("no record is missing")
        };
        assert!(hint.contains("Sign in"), "{hint}");
    }
}
