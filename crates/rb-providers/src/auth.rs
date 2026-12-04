use crate::credential::{Availability, Credential, CredentialError, CredentialSource, Secret};
use crate::stored::{CredentialsFile, StoredCredential, StoredOAuth};
use anyhow::{Result, anyhow};
use async_trait::async_trait;
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use rand::distributions::{Alphanumeric, DistString};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::process::Command;
use url::form_urlencoded;

/// Where OpenAI's OAuth endpoints live unless a provider entry says otherwise.
const DEFAULT_AUTH_BASE_URL: &str = "https://auth.openai.com";
const CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
const REDIRECT_BIND_HOST: &str = "127.0.0.1";
const REDIRECT_PUBLIC_HOST: &str = "localhost";
const REDIRECT_PORT: u16 = 1455;
const REDIRECT_PATH: &str = "/auth/callback";
/// The waits between tries of a refresh that failed for a reason that may
/// pass: the network, or the token endpoint failing.
const REFRESH_RETRY_DELAYS: [std::time::Duration; 2] = [
    std::time::Duration::from_millis(250),
    std::time::Duration::from_secs(1),
];

/// The stored OAuth login of one account. The record is the vendor's token
/// response: `refresh` rotates, so a refresh token is used once.
#[derive(Clone, PartialEq, Eq)]
pub struct OAuthRecord {
    pub refresh: String,
    pub access: String,
    pub expires: u64,
    pub account_id: Option<String>,
    pub id_token: Option<String>,
}

// Tokens are secrets: the shape prints, the values do not.
impl std::fmt::Debug for OAuthRecord {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OAuthRecord")
            .field("expires", &self.expires)
            .field("account_id", &self.account_id)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Deserialize)]
struct TokenResponse {
    access_token: String,
    /// A refresh may leave this out, and the codex CLI then keeps the
    /// stored one.
    refresh_token: Option<String>,
    expires_in: Option<u64>,
    id_token: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct AuthLock {
    pid: u32,
    authorize_url: String,
    created_at: u64,
    #[serde(default)]
    login_id: Option<String>,
}

#[derive(Debug)]
struct OAuthCallback {
    code: String,
}

#[derive(Debug)]
struct PkceCodes {
    verifier: String,
    challenge: String,
}

/// Where the logins and the login lock live. The caller resolves them, so
/// this module reads no configuration of its own.
#[derive(Clone, Debug)]
pub struct AuthPaths {
    /// `secrets.json`, which holds one login per provider name.
    pub secrets_path: PathBuf,
    /// The lock a browser sign-in in progress holds.
    pub login_lock_path: PathBuf,
}

/// Where OAuth logins are kept, one per provider name. The default is
/// `secrets.json` in the data dir ([`FileOAuthStore`]). A host that keeps
/// its credentials in a keyring or an encrypted store implements this and
/// hands it to the engine.
#[async_trait]
pub trait OAuthStore: Send + Sync + std::fmt::Debug {
    async fn load(&self, provider: &str) -> Result<Option<OAuthRecord>>;
    /// Write the record through at once. A rotated refresh token that is
    /// not saved is lost.
    async fn save(&self, provider: &str, record: &OAuthRecord) -> Result<()>;
    /// Whether a record exists, without reading its content or the network.
    fn exists(&self, provider: &str) -> bool;
    /// Names the account the store holds for `provider`, equal for every
    /// handle on the same one. Refreshes of the same account take turns,
    /// because the refresh token rotates and only one refresh can spend it.
    /// The default tells stores apart by address, which suits a host that
    /// keeps one shared handle. A store that is opened again for each use
    /// names its location.
    fn identity(&self, provider: &str) -> String {
        format!("store@{:p}/{provider}", self as *const Self)
    }
}

/// The default store: `secrets.json` in the data dir, mode 0600.
#[derive(Clone, Debug)]
pub struct FileOAuthStore(pub AuthPaths);

#[async_trait]
impl OAuthStore for FileOAuthStore {
    async fn load(&self, provider: &str) -> Result<Option<OAuthRecord>> {
        load_auth(&self.0, provider).await
    }

    async fn save(&self, provider: &str, record: &OAuthRecord) -> Result<()> {
        save_auth(&self.0, provider, record).await
    }

    fn exists(&self, provider: &str) -> bool {
        CredentialsFile::at(&self.0.secrets_path)
            .oauth(provider)
            .is_some()
    }

    fn identity(&self, provider: &str) -> String {
        login_identity(&self.0, provider)
    }
}

/// What names one stored login: the file and the provider in it.
fn login_identity(paths: &AuthPaths, provider: &str) -> String {
    format!("{}#{provider}", paths.secrets_path.display())
}

/// The lock that makes refreshes of one stored sign-in take turns. Every
/// provider entry that reads the same login shares it, and so does the
/// interactive login, so the lock belongs to the store and not to an entry.
fn refresh_lock(identity: String) -> Arc<tokio::sync::Mutex<()>> {
    static LOCKS: std::sync::OnceLock<
        std::sync::Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    > = std::sync::OnceLock::new();
    LOCKS
        .get_or_init(Default::default)
        .lock()
        .expect("refresh lock table")
        .entry(identity)
        .or_default()
        .clone()
}

/// The OAuth endpoints of one vendor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OAuthEndpoints {
    pub authorize_url: String,
    pub token_url: String,
}

impl OAuthEndpoints {
    /// OpenAI's endpoints under `base_url`, which defaults to OpenAI's own
    /// host.
    pub fn openai(base_url: Option<&str>) -> Self {
        let base = base_url
            .unwrap_or(DEFAULT_AUTH_BASE_URL)
            .trim_end_matches('/');
        Self {
            authorize_url: format!("{base}/oauth/authorize"),
            token_url: format!("{base}/oauth/token"),
        }
    }
}

/// An account's token, kept fresh. [`access`](OAuthProfile::access) returns
/// a token that is good for at least a minute and refreshes an expiring one.
/// Concurrent callers share one refresh, also across profiles on the same
/// store, so a rotated refresh token is never spent twice in this process.
#[derive(Debug)]
pub struct OAuthProfile {
    store: Arc<dyn OAuthStore>,
    /// The provider whose login this profile keeps fresh.
    provider: String,
    endpoints: OAuthEndpoints,
    client: reqwest::Client,
    refreshing: Arc<tokio::sync::Mutex<()>>,
}

impl OAuthProfile {
    pub fn new(
        store: Arc<dyn OAuthStore>,
        provider: impl Into<String>,
        endpoints: OAuthEndpoints,
        http: &crate::kinds::HttpOptions,
    ) -> Self {
        let provider = provider.into();
        Self {
            refreshing: refresh_lock(store.identity(&provider)),
            store,
            provider,
            endpoints,
            client: http.streaming_client(),
        }
    }

    pub fn exists(&self) -> bool {
        self.store.exists(&self.provider)
    }

    async fn stored(&self) -> Result<OAuthRecord, CredentialError> {
        self.store
            .load(&self.provider)
            .await
            .map_err(|error| {
                CredentialError::failed(format!("could not read the sign-in: {error}"))
            })?
            .ok_or_else(|| {
                CredentialError::missing("OpenAI auth missing. Run rustbucket to sign in.")
            })
    }

    /// A record whose token is not about to expire.
    pub async fn access(&self) -> Result<OAuthRecord, CredentialError> {
        self.access_classified()
            .await
            .map_err(AccessFailure::into_credential_error)
    }

    /// [`access`](Self::access) with the failure classified, for a caller
    /// that can act on a stored sign-in the endpoint has refused.
    async fn access_classified(&self) -> Result<OAuthRecord, AccessFailure> {
        let record = self.stored().await.map_err(AccessFailure::Failed)?;
        if record.expires > now_unix() + 60 {
            return Ok(record);
        }
        let _one_at_a_time = self.refreshing.lock().await;
        // Another caller may have refreshed while this one waited.
        let record = self.stored().await.map_err(AccessFailure::Failed)?;
        if record.expires > now_unix() + 60 {
            return Ok(record);
        }
        self.refresh(record).await
    }

    /// The endpoint rejected `rejected`, the access token last handed out.
    /// Refresh, unless another caller already replaced it.
    pub async fn replace_rejected(&self, rejected: &str) -> Result<OAuthRecord, CredentialError> {
        let _one_at_a_time = self.refreshing.lock().await;
        let record = self.stored().await?;
        if record.access != rejected {
            return Ok(record);
        }
        self.refresh(record)
            .await
            .map_err(AccessFailure::into_credential_error)
    }

    async fn refresh(&self, record: OAuthRecord) -> Result<OAuthRecord, AccessFailure> {
        let fail = |what: &str, error: &dyn std::fmt::Display| {
            AccessFailure::Failed(CredentialError::failed(format!(
                "could not refresh the sign-in ({what}): {error}"
            )))
        };
        let mut delays = REFRESH_RETRY_DELAYS.iter();
        let tokens = loop {
            match refresh_access_token(&self.client, &self.endpoints, &record.refresh).await {
                Ok(tokens) => break tokens,
                Err(RefreshFailure::Rejected(why)) => {
                    return Err(AccessFailure::Rejected(why));
                }
                Err(RefreshFailure::Transient(error)) => match delays.next() {
                    Some(delay) => {
                        tracing::warn!(%error, "refreshing the sign-in failed, trying again");
                        tokio::time::sleep(*delay).await;
                    }
                    None => return Err(fail("token endpoint", &error)),
                },
            }
        };
        let refreshed = token_response_to_record_with_fallback(tokens, Some(record))
            .map_err(|error| fail("token response", &error))?;
        self.store
            .save(&self.provider, &refreshed)
            .await
            .map_err(|error| fail("saving it", &error))?;
        Ok(refreshed)
    }
}

/// Why [`OAuthProfile`] could not hand out a record. The refusal of a
/// refresh token is final for the stored sign-in: only a new interactive
/// login replaces it.
#[derive(Debug)]
enum AccessFailure {
    /// The token endpoint refused the refresh token. `why` says what
    /// happened, in words for the user.
    Rejected(String),
    /// Anything else: the record is missing or the refresh could not be
    /// completed. The message is already for the user.
    Failed(CredentialError),
}

impl AccessFailure {
    fn into_credential_error(self) -> CredentialError {
        match self {
            Self::Rejected(why) => CredentialError::failed(format!(
                "The ChatGPT sign-in can no longer be refreshed: {why}. Sign in again from /providers."
            )),
            Self::Failed(error) => error,
        }
    }
}

/// An [`OAuthProfile`] as a credential source: the access token as a bearer
/// token with its account id.
#[derive(Debug)]
pub struct OAuthCredential {
    profile: Arc<OAuthProfile>,
}

impl OAuthCredential {
    pub fn new(profile: Arc<OAuthProfile>) -> Self {
        Self { profile }
    }

    fn bearer(record: OAuthRecord) -> Credential {
        Credential::Bearer {
            token: Secret::new(record.access),
            account_id: record.account_id,
        }
    }
}

#[async_trait]
impl CredentialSource for OAuthCredential {
    fn availability(&self) -> Availability {
        if self.profile.exists() {
            Availability::Available
        } else {
            Availability::Missing("not signed in. Sign in from /providers.".to_string())
        }
    }

    async fn credential(&self) -> Result<Credential, CredentialError> {
        Ok(Self::bearer(self.profile.access().await?))
    }

    async fn refresh(&self, rejected: &Credential) -> Result<bool, CredentialError> {
        // The token the failing request carried, not the newest one handed
        // out: a 401 on an old token must not refresh a token that is good.
        let rejected = rejected.secret().map(Secret::expose);
        let record = match rejected {
            Some(rejected) => self.profile.replace_rejected(rejected).await?,
            None => self.profile.access().await?,
        };
        Ok(Some(record.access.as_str()) != rejected)
    }
}

/// State of the OpenAI OAuth record on disk. `Stale` means the short-lived
/// access token has expired; its refresh token may still recover it, but the
/// provider picker should not describe it as a current sign-in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OpenAiLoginStatus {
    Missing,
    Stale,
    Current,
}

/// Inspect the stored OpenAI OAuth record without touching the network.
pub async fn openai_login_status(paths: &AuthPaths, provider: &str) -> OpenAiLoginStatus {
    match load_auth(paths, provider).await.ok().flatten() {
        None => OpenAiLoginStatus::Missing,
        Some(record) if record.expires <= now_unix() + 60 => OpenAiLoginStatus::Stale,
        Some(_) => OpenAiLoginStatus::Current,
    }
}

/// Whether an OpenAI OAuth token is currently stored, regardless of expiry.
pub async fn openai_logged_in(paths: &AuthPaths, provider: &str) -> bool {
    openai_login_status(paths, provider).await != OpenAiLoginStatus::Missing
}

/// What a stored record that needed a refresh said.
#[derive(Debug)]
enum StoredSignIn {
    /// The refresh token is dead: the endpoint refused it, and only a new
    /// interactive login replaces the record.
    Dead(String),
    /// The refresh could not be completed. A later try may work, so the
    /// login stops instead of opening a browser.
    Unreachable(CredentialError),
}

/// Run the OpenAI OAuth login, reporting the authorize URL through `on_url`
/// as soon as it is known so a UI can offer explicit browser and copy actions.
/// The daemon drives it on a runtime `ProviderLogin` request.
/// `endpoints` are the entry's own, so a sign-in through a proxy goes to the
/// proxy, as the refresh of the token it yields does.
pub async fn login_openai_reporting(
    paths: &AuthPaths,
    provider: &str,
    endpoints: &OAuthEndpoints,
    on_url: impl Fn(&str) + Send,
) -> Result<OAuthRecord> {
    login_reporting(paths, provider, endpoints, on_url, |_| Ok(())).await
}

/// Start a fresh interactive OpenAI OAuth flow even when a record is already
/// stored. This is the explicit `/providers` action; unlike ordinary
/// credential access it must let the user change accounts and replace a stale
/// record without requiring a separate key or deleting state by hand.
pub async fn relogin_openai_reporting(
    paths: &AuthPaths,
    provider: &str,
    endpoints: &OAuthEndpoints,
    on_url: impl Fn(&str) + Send,
) -> Result<OAuthRecord> {
    interactive_login_reporting(paths, provider, endpoints, on_url, |_| Ok(())).await
}

/// The login with the browser opener named, so a test can hold it back.
/// A stored sign-in is refreshed first; one whose refresh token the
/// endpoint refused is dead, and the interactive sign-in that follows
/// replaces its record once it completes.
async fn login_reporting(
    paths: &AuthPaths,
    provider: &str,
    endpoints: &OAuthEndpoints,
    on_url: impl Fn(&str) + Send,
    open: impl Fn(&str) -> Result<()> + Send,
) -> Result<OAuthRecord> {
    if let Some(auth) = load_auth(paths, provider).await? {
        match refresh_if_needed(paths, provider, endpoints, auth).await {
            Ok(record) => return Ok(record),
            // "Sign in again" must be possible while the dead record stays
            // on disk, or the error asks for what nothing can do.
            Err(StoredSignIn::Dead(why)) => tracing::info!(
                why,
                "the stored ChatGPT sign-in cannot be refreshed; signing in again"
            ),
            Err(StoredSignIn::Unreachable(error)) => return Err(anyhow!(error.message)),
        }
    }
    interactive_login_reporting(paths, provider, endpoints, on_url, open).await
}

pub async fn auth_login_pid(paths: &AuthPaths) -> Result<Option<u32>> {
    let Some(lock) = load_auth_lock(paths).await? else {
        return Ok(None);
    };

    if pid_exists(lock.pid) {
        return Ok(Some(lock.pid));
    }

    remove_auth_lock(paths).await?;
    Ok(None)
}

pub async fn kill_auth_login(paths: &AuthPaths) -> Result<bool> {
    let Some(pid) = auth_login_pid(paths).await? else {
        return Ok(false);
    };

    Command::new("kill")
        .arg(pid.to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await?;

    for _ in 0..50 {
        if !pid_exists(pid) {
            let _ = remove_auth_lock(paths).await;
            return Ok(true);
        }
        tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;
    }

    Err(anyhow!("auth login pid={pid} did not exit after kill"))
}

/// The interactive sign-in, with a URL sink so the daemon's `ProviderLogin`
/// handler can surface the authorize URL through its own channel.
async fn interactive_login_reporting(
    paths: &AuthPaths,
    provider: &str,
    endpoints: &OAuthEndpoints,
    on_url: impl Fn(&str),
    open: impl Fn(&str) -> Result<()> + Send,
) -> Result<OAuthRecord> {
    if let Some(dir) = paths.login_lock_path.parent() {
        tokio::fs::create_dir_all(dir).await?;
    }

    if let Some(existing) = wait_for_in_progress_auth(paths, provider, &on_url).await? {
        return Ok(existing);
    }

    let redirect_uri = redirect_uri();
    let pkce = generate_pkce();
    let state = random_string(32);
    let authorize_url = build_authorize_url(endpoints, &redirect_uri, &pkce, &state)?;
    let listener = bind_oauth_listener()?;

    write_auth_lock(
        paths,
        &AuthLock {
            pid: std::process::id(),
            authorize_url: authorize_url.clone(),
            created_at: now_unix(),
            login_id: Some(state.clone()),
        },
    )
    .await?;

    on_url(&authorize_url);
    let _ = open(&authorize_url);

    let callback = match wait_for_oauth_callback(listener, &state).await {
        Ok(callback) => callback,
        Err(error) => {
            let _ = remove_auth_lock(paths).await;
            return Err(error);
        }
    };
    // Serialize the exchange and save with refreshes of the old record. A
    // refresh that began while the browser was open finishes first; this new
    // interactive credential then wins and cannot be overwritten afterward.
    let refreshing = refresh_lock(login_identity(paths, provider));
    let _one_at_a_time = refreshing.lock().await;
    let tokens = exchange_code_for_tokens(endpoints, &callback.code, &redirect_uri, &pkce).await?;
    let record = token_response_to_record(tokens)?;
    save_auth_with_login_id(paths, provider, &record, Some(&state)).await?;
    let _ = remove_auth_lock(paths).await;
    println!("ChatGPT sign-in complete.");
    Ok(record)
}

async fn wait_for_in_progress_auth(
    paths: &AuthPaths,
    provider: &str,
    on_url: impl Fn(&str),
) -> Result<Option<OAuthRecord>> {
    let Some(lock) = load_auth_lock(paths).await? else {
        return Ok(None);
    };

    if !pid_exists(lock.pid) {
        remove_auth_lock(paths).await?;
        return Ok(None);
    }

    println!("ChatGPT sign-in is already in progress.");
    println!("Reuse this URL:");
    println!("{}", lock.authorize_url);
    on_url(&lock.authorize_url);

    let deadline = tokio::time::Instant::now() + tokio::time::Duration::from_secs(300);
    loop {
        let stored = CredentialsFile::at(&paths.secrets_path).oauth(provider);
        if let Some(stored) = stored
            && stored.login_id == lock.login_id
            && lock.login_id.is_some()
        {
            return Ok(Some(OAuthRecord::from(&stored)));
        }

        if tokio::time::Instant::now() >= deadline {
            return Err(anyhow!("timed out waiting for ChatGPT sign-in to complete"));
        }

        if !pid_exists(lock.pid) {
            let _ = remove_auth_lock(paths).await;
            return Err(anyhow!(
                "ChatGPT sign-in process exited before authentication completed"
            ));
        }

        tokio::time::sleep(tokio::time::Duration::from_millis(500)).await;
    }
}

async fn refresh_if_needed(
    paths: &AuthPaths,
    provider: &str,
    endpoints: &OAuthEndpoints,
    auth: OAuthRecord,
) -> Result<OAuthRecord, StoredSignIn> {
    if auth.expires > now_unix() + 60 {
        return Ok(auth);
    }
    // Through a profile, so the refresh takes the lock requests share and
    // reads the record again under it. A request may have refreshed already,
    // and the refresh token it spent is not good any more.
    let profile = OAuthProfile::new(
        Arc::new(FileOAuthStore(paths.clone())),
        provider,
        endpoints.clone(),
        &crate::kinds::HttpOptions::default(),
    );
    profile
        .access_classified()
        .await
        .map_err(|failure| match failure {
            AccessFailure::Rejected(why) => StoredSignIn::Dead(why),
            AccessFailure::Failed(error) => StoredSignIn::Unreachable(error),
        })
}

pub(crate) async fn load_auth(paths: &AuthPaths, provider: &str) -> Result<Option<OAuthRecord>> {
    Ok(CredentialsFile::at(&paths.secrets_path)
        .oauth(provider)
        .map(|stored| OAuthRecord::from(&stored)))
}

async fn save_auth(paths: &AuthPaths, provider: &str, auth: &OAuthRecord) -> Result<()> {
    save_auth_with_login_id(paths, provider, auth, None).await
}

/// Store `auth` as the login of `provider`. The sign-in that wrote it, when
/// there is one, is named by `login_id`; a refresh keeps the name of the
/// sign-in that came before it.
async fn save_auth_with_login_id(
    paths: &AuthPaths,
    provider: &str,
    auth: &OAuthRecord,
    login_id: Option<&str>,
) -> Result<()> {
    let file = CredentialsFile::at(&paths.secrets_path);
    let provider = provider.to_string();
    let auth = auth.clone();
    let login_id = login_id.map(str::to_owned);
    // The file lock can wait on another process: not on a runtime thread.
    tokio::task::spawn_blocking(move || {
        file.update(&provider, |slot| {
            let kept = match slot {
                Some(StoredCredential::OAuth(old)) => old.login_id.take(),
                _ => None,
            };
            *slot = Some(StoredCredential::OAuth(StoredOAuth {
                access: auth.access,
                refresh: auth.refresh,
                expires: auth.expires,
                account_id: auth.account_id,
                id_token: auth.id_token,
                login_id: login_id.or(kept),
            }));
        })
    })
    .await??;
    Ok(())
}

/// Write `contents` to `path` through a new file that only the owner can
/// read from the moment it exists, then move it into place. The secret is
/// never readable by others, not even between a write and a chmod, and a
/// reader never sees it half written.
async fn write_private(path: &std::path::Path, contents: &str) -> Result<()> {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".{}.tmp", random_string(8)));
    let temp = path.with_file_name(name);
    let mut file = tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temp)
        .await?;
    let written = async {
        file.write_all(contents.as_bytes()).await?;
        file.sync_all().await?;
        tokio::fs::rename(&temp, path).await
    }
    .await;
    if written.is_err() {
        let _ = tokio::fs::remove_file(&temp).await;
    }
    Ok(written?)
}

fn bind_oauth_listener() -> Result<TcpListener> {
    let listener = std::net::TcpListener::bind((REDIRECT_BIND_HOST, REDIRECT_PORT))
        .map_err(|error| anyhow!("failed to bind OAuth callback port {REDIRECT_PORT}: {error}"))?;
    listener.set_nonblocking(true)?;
    Ok(TcpListener::from_std(listener)?)
}

async fn wait_for_oauth_callback(
    listener: TcpListener,
    expected_state: &str,
) -> Result<OAuthCallback> {
    let (mut stream, _) = listener.accept().await?;
    let mut buffer = [0_u8; 8192];
    let read = stream.read(&mut buffer).await?;
    let request = String::from_utf8_lossy(&buffer[..read]);
    let request_line = request
        .lines()
        .next()
        .ok_or_else(|| anyhow!("missing callback request line"))?;

    let path = request_line
        .split_whitespace()
        .nth(1)
        .ok_or_else(|| anyhow!("missing callback path"))?;

    let (route, query) = path
        .split_once('?')
        .ok_or_else(|| anyhow!("missing callback query"))?;

    if route != REDIRECT_PATH {
        return Err(anyhow!("unexpected callback path"));
    }

    let params: HashMap<String, String> = form_urlencoded::parse(query.as_bytes())
        .into_owned()
        .collect();

    let response = b"HTTP/1.1 200 OK\r\ncontent-type: text/html\r\nconnection: close\r\n\r\n<html><body><h1>Rustbucket sign-in complete</h1><p>You can return to the terminal.</p></body></html>";
    stream.write_all(response).await?;
    stream.shutdown().await?;

    let state = params
        .get("state")
        .ok_or_else(|| anyhow!("missing oauth state"))?;
    if state != expected_state {
        return Err(anyhow!("oauth state mismatch"));
    }

    let code = params
        .get("code")
        .cloned()
        .ok_or_else(|| anyhow!("missing oauth code"))?;

    Ok(OAuthCallback { code })
}

async fn write_auth_lock(paths: &AuthPaths, lock: &AuthLock) -> Result<()> {
    let contents = serde_json::to_string_pretty(lock)?;
    // The lock file carries the OAuth authorize URL (with the CSRF `state`
    // nonce) and the daemon PID, so restrict it like `save_auth` does.
    write_private(&paths.login_lock_path, &contents).await
}

async fn load_auth_lock(paths: &AuthPaths) -> Result<Option<AuthLock>> {
    if !tokio::fs::try_exists(&paths.login_lock_path)
        .await
        .unwrap_or(false)
    {
        return Ok(None);
    }

    let contents = tokio::fs::read_to_string(&paths.login_lock_path).await?;
    Ok(Some(serde_json::from_str(&contents)?))
}

async fn remove_auth_lock(paths: &AuthPaths) -> Result<()> {
    if tokio::fs::try_exists(&paths.login_lock_path)
        .await
        .unwrap_or(false)
    {
        tokio::fs::remove_file(&paths.login_lock_path).await?;
    }
    Ok(())
}

async fn exchange_code_for_tokens(
    endpoints: &OAuthEndpoints,
    code: &str,
    redirect_uri: &str,
    pkce: &PkceCodes,
) -> Result<TokenResponse> {
    let client = reqwest::Client::new();
    let response = client
        .post(&endpoints.token_url)
        .form(&[
            ("grant_type", "authorization_code"),
            ("code", code),
            ("redirect_uri", redirect_uri),
            ("client_id", CLIENT_ID),
            ("code_verifier", pkce.verifier.as_str()),
        ])
        .send()
        .await?
        .error_for_status()?;

    Ok(response.json().await?)
}

/// Why a refresh failed.
#[derive(Debug)]
enum RefreshFailure {
    /// The token endpoint refused the refresh token, in words for the user.
    /// Only signing in again helps.
    Rejected(String),
    /// The network or the endpoint failed. A later try may work.
    Transient(String),
}

async fn refresh_access_token(
    client: &reqwest::Client,
    endpoints: &OAuthEndpoints,
    refresh_token: &str,
) -> Result<TokenResponse, RefreshFailure> {
    // A JSON body with no scope, as the codex CLI sends it.
    let response = client
        .post(&endpoints.token_url)
        .json(&serde_json::json!({
            "client_id": CLIENT_ID,
            "grant_type": "refresh_token",
            "refresh_token": refresh_token,
        }))
        .send()
        .await
        .map_err(|error| RefreshFailure::Transient(error.without_url().to_string()))?;
    let status = response.status();
    if !status.is_success() {
        let body = response.text().await.unwrap_or_default();
        return Err(refresh_refusal(status, &body));
    }
    response
        .json()
        .await
        .map_err(|error| RefreshFailure::Transient(format!("unreadable answer: {error}")))
}

/// What a refused refresh means. As in the codex CLI, a 401, an
/// `invalid_grant` 400 and the codes that name a dead refresh token are
/// final. Anything else, a 5xx above all, may pass.
fn refresh_refusal(status: reqwest::StatusCode, body: &str) -> RefreshFailure {
    let json = serde_json::from_str::<serde_json::Value>(body.trim()).ok();
    let text = |value: Option<&serde_json::Value>| {
        value
            .and_then(serde_json::Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_ascii_lowercase)
    };
    let code = json.as_ref().and_then(|json| {
        text(json.get("error"))
            .or_else(|| text(json.get("error").and_then(|e| e.get("code"))))
            .or_else(|| text(json.get("code")))
    });
    let why = match code.as_deref() {
        Some("refresh_token_expired") => "the refresh token has expired",
        Some("refresh_token_reused") => "the refresh token was already used",
        Some("refresh_token_invalidated") => "the refresh token was revoked",
        Some("invalid_grant") if status == reqwest::StatusCode::BAD_REQUEST => {
            "the refresh token is not valid"
        }
        _ if status == reqwest::StatusCode::UNAUTHORIZED => "the token endpoint refused it",
        _ => return RefreshFailure::Transient(format!("token endpoint answered {status}")),
    };
    RefreshFailure::Rejected(why.to_string())
}

fn token_response_to_record(tokens: TokenResponse) -> Result<OAuthRecord> {
    token_response_to_record_with_fallback(tokens, None)
}

/// The record a token response makes. A field the response leaves out is
/// kept from `previous`, the record a refresh replaces.
fn token_response_to_record_with_fallback(
    tokens: TokenResponse,
    previous: Option<OAuthRecord>,
) -> Result<OAuthRecord> {
    let expires = now_unix() + tokens.expires_in.unwrap_or(3600);
    let (refresh_fallback, account_id_fallback, id_token_fallback) = match previous {
        Some(previous) => (
            Some(previous.refresh),
            previous.account_id,
            previous.id_token,
        ),
        None => (None, None, None),
    };
    let account_id = match tokens.id_token.as_deref() {
        Some(id_token) => extract_account_id(id_token).or(account_id_fallback),
        None => account_id_fallback,
    };
    let refresh = tokens
        .refresh_token
        .or(refresh_fallback)
        .ok_or_else(|| anyhow!("the token response has no refresh token"))?;

    Ok(OAuthRecord {
        refresh,
        access: tokens.access_token,
        expires,
        account_id,
        id_token: tokens.id_token.or(id_token_fallback),
    })
}

fn build_authorize_url(
    endpoints: &OAuthEndpoints,
    redirect_uri: &str,
    pkce: &PkceCodes,
    state: &str,
) -> Result<String> {
    let mut url = url::Url::parse(&endpoints.authorize_url)?;
    url.query_pairs_mut()
        .append_pair("response_type", "code")
        .append_pair("client_id", CLIENT_ID)
        .append_pair("redirect_uri", redirect_uri)
        .append_pair("scope", "openid profile email offline_access")
        .append_pair("code_challenge", &pkce.challenge)
        .append_pair("code_challenge_method", "S256")
        .append_pair("id_token_add_organizations", "true")
        .append_pair("codex_cli_simplified_flow", "true")
        .append_pair("state", state)
        .append_pair("originator", "rustbucket");
    Ok(url.to_string())
}

fn generate_pkce() -> PkceCodes {
    let verifier = random_string(64);
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
    PkceCodes {
        verifier,
        challenge,
    }
}

fn random_string(length: usize) -> String {
    Alphanumeric.sample_string(&mut rand::thread_rng(), length)
}

fn redirect_uri() -> String {
    format!("http://{REDIRECT_PUBLIC_HOST}:{REDIRECT_PORT}{REDIRECT_PATH}")
}

fn extract_account_id(id_token: &str) -> Option<String> {
    let payload = id_token.split('.').nth(1)?;
    let decoded = URL_SAFE_NO_PAD.decode(payload).ok()?;
    let value: serde_json::Value = serde_json::from_slice(&decoded).ok()?;

    value
        .get("chatgpt_account_id")
        .and_then(|v| v.as_str())
        .map(ToOwned::to_owned)
        .or_else(|| {
            value
                .get("https://api.openai.com/auth")
                .and_then(|v| v.get("chatgpt_account_id"))
                .and_then(|v| v.as_str())
                .map(ToOwned::to_owned)
        })
}

fn now_unix() -> u64 {
    use std::time::{SystemTime, UNIX_EPOCH};

    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or_default()
}

/// Whether a process with this id is running. A zombie is not: it has died
/// and only waits for its parent to collect it, but `kill(pid, 0)` still
/// succeeds on it. A daemon killed under the client that started it stays a
/// zombie for as long as that client lives.
///
/// A private copy: the client half of `daemon` keeps the other, so neither
/// module needs a shared helper module below both.
fn pid_exists(pid: u32) -> bool {
    if unsafe { libc::kill(pid as i32, 0) } != 0 {
        return false;
    }
    !is_zombie(pid)
}

fn is_zombie(pid: u32) -> bool {
    // `pid (comm) S ...`: the name may hold spaces and parentheses, so the
    // state follows the last closing parenthesis. Without /proc the process
    // counts as alive.
    std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .ok()
        .and_then(|stat| {
            let after = &stat[stat.rfind(')')? + 1..];
            after.trim_start().chars().next()
        })
        == Some('Z')
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn extracts_account_id_from_nested_claim() {
        let payload = serde_json::json!({
            "https://api.openai.com/auth": {
                "chatgpt_account_id": "acct_test"
            }
        });
        let encoded = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&payload).unwrap());
        let jwt = format!("header.{encoded}.sig");
        assert_eq!(extract_account_id(&jwt).as_deref(), Some("acct_test"));
    }

    #[tokio::test]
    async fn save_auth_persists_record_with_restrictive_permissions() {
        // Regression guard for save_auth: the auth file must be written as
        // JSON and locked down to owner read/write only (0o600), even over a
        // file that was readable by others.
        let dir = tempfile::tempdir().expect("tempdir");
        let config = test_config(dir.path());
        let record = OAuthRecord {
            refresh: "refresh-token".to_string(),
            access: "access-token".to_string(),
            expires: 0,
            account_id: Some("acct_test".to_string()),
            id_token: None,
        };
        std::fs::write(&config.secrets_path, "{}").unwrap();
        std::fs::set_permissions(&config.secrets_path, std::fs::Permissions::from_mode(0o644))
            .unwrap();

        save_auth(&config, P, &record).await.expect("save_auth");

        // The auth record is written out as JSON.
        let contents = std::fs::read_to_string(&config.secrets_path).expect("read auth");
        let parsed: serde_json::Value = serde_json::from_str(&contents).expect("parse auth json");
        assert_eq!(parsed["providers"][P]["type"], "oauth");
        assert_eq!(parsed["providers"][P]["access"], "access-token");
        assert_eq!(parsed["providers"][P]["account_id"], "acct_test");

        // The file is locked down to owner read/write only (0o600).
        let mode = std::fs::metadata(&config.secrets_path)
            .expect("metadata")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
        // The file it was written through is gone.
        let mut names: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        names.sort();
        assert_eq!(names, ["secrets.json", "secrets.json.lock"]);
    }

    /// The provider the tests sign in.
    const P: &str = "openai-chatgpt";

    fn test_config(dir: &std::path::Path) -> AuthPaths {
        AuthPaths {
            secrets_path: dir.join("secrets.json"),
            login_lock_path: dir.join("secrets.login.lock"),
        }
    }

    #[tokio::test]
    async fn login_status_distinguishes_missing_stale_and_current_records() {
        let dir = tempfile::tempdir().unwrap();
        let paths = test_config(dir.path());
        assert_eq!(
            openai_login_status(&paths, P).await,
            OpenAiLoginStatus::Missing
        );

        save_auth(&paths, P, &record("stale", 0)).await.unwrap();
        assert_eq!(
            openai_login_status(&paths, P).await,
            OpenAiLoginStatus::Stale
        );

        save_auth(&paths, P, &record("current", now_unix() + 3600))
            .await
            .unwrap();
        assert_eq!(
            openai_login_status(&paths, P).await,
            OpenAiLoginStatus::Current
        );
    }

    #[tokio::test]
    async fn a_refresh_does_not_complete_another_interactive_login() {
        let dir = tempfile::tempdir().unwrap();
        let paths = test_config(dir.path());
        save_auth(&paths, P, &record("old", 0)).await.unwrap();
        write_auth_lock(
            &paths,
            &AuthLock {
                pid: std::process::id(),
                authorize_url: "https://auth.example/authorize".into(),
                created_at: now_unix(),
                login_id: Some("browser-flow".into()),
            },
        )
        .await
        .unwrap();

        let waiting = wait_for_in_progress_auth(&paths, P, |_| {});
        tokio::pin!(waiting);
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(50), &mut waiting)
                .await
                .is_err()
        );
        save_auth(
            &paths,
            P,
            &record("refreshed-old-account", now_unix() + 3600),
        )
        .await
        .unwrap();
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(650), &mut waiting)
                .await
                .is_err(),
            "a refresh must not complete the browser flow"
        );

        let new_login = record("new-account", now_unix() + 3600);
        save_auth_with_login_id(&paths, P, &new_login, Some("browser-flow"))
            .await
            .unwrap();
        assert_eq!(
            tokio::time::timeout(std::time::Duration::from_secs(2), &mut waiting)
                .await
                .unwrap()
                .unwrap()
                .unwrap(),
            new_login
        );
    }

    /// The auth lock file embeds the OAuth authorize URL (with the CSRF
    /// `state` nonce) and the daemon PID. It must be created `0o600` so it
    /// is not world-readable per umask, matching `save_auth`. Before the
    /// fix `write_auth_lock` left the file at `0o644`.
    #[tokio::test]
    async fn write_auth_lock_restricts_file_permissions() {
        // Pin umask to 0o022 so the buggy "write only" path produces a
        // deterministic 0o644 regardless of the runner's default umask.
        let prev_umask = unsafe { libc::umask(0o022) };

        let tmp = tempfile::tempdir().unwrap();
        let config = test_config(tmp.path());
        let lock = AuthLock {
            pid: 12345,
            authorize_url: "https://auth.openai.com/oauth/authorize?state=csrf_secret".to_string(),
            created_at: 0,
            login_id: None,
        };

        write_auth_lock(&config, &lock).await.unwrap();

        unsafe { libc::umask(prev_umask) };

        let mode = std::fs::metadata(&config.login_lock_path)
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(
            mode & 0o777,
            0o600,
            "auth lock file should be 0o600, was {mode:#o}"
        );
    }

    /// A token endpoint on a local port. Every request gets a fresh token
    /// pair, and its form body is kept.
    async fn token_server() -> (String, Arc<std::sync::Mutex<Vec<String>>>) {
        token_server_with(|index| {
            (
                200,
                format!(
                    r#"{{"access_token":"access-{index}","refresh_token":"refresh-{index}","expires_in":3600}}"#
                ),
            )
        })
        .await
    }

    /// A token endpoint that answers request `index` with the status and
    /// body of `reply(index)`.
    async fn token_server_with(
        reply: fn(usize) -> (u16, String),
    ) -> (String, Arc<std::sync::Mutex<Vec<String>>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let bodies = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let seen = bodies.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    return;
                };
                let seen = seen.clone();
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 4096];
                    let (head_end, length) = loop {
                        let n = stream.read(&mut chunk).await.unwrap_or(0);
                        if n == 0 {
                            return;
                        }
                        buf.extend_from_slice(&chunk[..n]);
                        let Some(at) = buf.windows(4).position(|w| w == b"\r\n\r\n") else {
                            continue;
                        };
                        let head = String::from_utf8_lossy(&buf[..at]).to_lowercase();
                        let length = head
                            .lines()
                            .find_map(|l| l.strip_prefix("content-length:")?.trim().parse().ok())
                            .unwrap_or(0usize);
                        break (at + 4, length);
                    };
                    while buf.len() < head_end + length {
                        let n = stream.read(&mut chunk).await.unwrap_or(0);
                        if n == 0 {
                            break;
                        }
                        buf.extend_from_slice(&chunk[..n]);
                    }
                    let index = {
                        let mut seen = seen.lock().unwrap();
                        seen.push(String::from_utf8_lossy(&buf[head_end..]).into_owned());
                        seen.len()
                    };
                    // A slow endpoint, so concurrent callers overlap.
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                    let (status, body) = reply(index);
                    let response = format!(
                        "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(response.as_bytes()).await;
                    let _ = stream.shutdown().await;
                });
            }
        });
        (base, bodies)
    }

    fn record(access: &str, expires: u64) -> OAuthRecord {
        OAuthRecord {
            refresh: "refresh-0".into(),
            access: access.into(),
            expires,
            account_id: Some("acct_1".into()),
            id_token: None,
        }
    }

    async fn profile_with(
        dir: &std::path::Path,
        base: &str,
        record: &OAuthRecord,
    ) -> (Arc<OAuthProfile>, Arc<FileOAuthStore>) {
        let store = Arc::new(FileOAuthStore(test_config(dir)));
        store.save(P, record).await.unwrap();
        let profile = OAuthProfile::new(
            store.clone(),
            P,
            OAuthEndpoints::openai(Some(base)),
            &crate::kinds::HttpOptions::default(),
        );
        (Arc::new(profile), store)
    }

    #[tokio::test]
    async fn default_login_reports_url_without_opening_browser() {
        let dir = tempfile::tempdir().unwrap();
        let paths = test_config(dir.path());
        let (url_tx, mut url_rx) = tokio::sync::watch::channel(String::new());
        let login = tokio::spawn(async move {
            relogin_openai_reporting(&paths, P, &OAuthEndpoints::openai(None), move |url| {
                let _ = url_tx.send(url.to_owned());
            })
            .await
        });
        tokio::time::timeout(std::time::Duration::from_secs(2), url_rx.changed())
            .await
            .expect("URL emitted")
            .expect("login still active");
        assert!(url_rx.borrow().starts_with("https://auth.openai.com/"));
        assert!(
            !login.is_finished(),
            "login waits for a user-initiated callback"
        );
        login.abort();
        let _ = login.await;
    }

    #[test]
    fn the_endpoints_follow_the_base_url() {
        let default = OAuthEndpoints::openai(None);
        assert_eq!(default.token_url, "https://auth.openai.com/oauth/token");
        assert_eq!(
            default.authorize_url,
            "https://auth.openai.com/oauth/authorize"
        );
        let proxy = OAuthEndpoints::openai(Some("http://127.0.0.1:9/"));
        assert_eq!(proxy.token_url, "http://127.0.0.1:9/oauth/token");
    }

    #[tokio::test]
    async fn an_expiring_token_is_refreshed_at_the_configured_endpoint_and_saved() {
        let dir = tempfile::tempdir().unwrap();
        let (base, bodies) = token_server().await;
        let (profile, store) = profile_with(dir.path(), &base, &record("stale", 0)).await;

        let fresh = profile.access().await.unwrap();

        assert_eq!(fresh.access, "access-1");
        assert_eq!(
            fresh.account_id.as_deref(),
            Some("acct_1"),
            "the account is kept"
        );
        let bodies = bodies.lock().unwrap().clone();
        assert_eq!(bodies.len(), 1);
        let body: serde_json::Value = serde_json::from_str(&bodies[0]).expect("a JSON body");
        assert_eq!(
            body,
            serde_json::json!({
                "client_id": CLIENT_ID,
                "grant_type": "refresh_token",
                "refresh_token": "refresh-0",
            })
        );
        // The rotated pair is on disk at once.
        let saved = store.load(P).await.unwrap().unwrap();
        assert_eq!(
            (saved.access.as_str(), saved.refresh.as_str()),
            ("access-1", "refresh-1")
        );
    }

    /// Regression: any failed refresh was final, so a moment of network
    /// trouble or a 5xx from the token endpoint ended the turn. The codex
    /// CLI tries again; so does the profile, a bounded number of times.
    #[tokio::test]
    async fn a_refresh_that_fails_for_a_moment_is_tried_again() {
        let dir = tempfile::tempdir().unwrap();
        let (base, bodies) = token_server_with(|index| match index {
            1 => (503, "upstream unavailable".to_string()),
            _ => (
                200,
                format!(r#"{{"access_token":"access-{index}","expires_in":3600}}"#),
            ),
        })
        .await;
        let (profile, _) = profile_with(dir.path(), &base, &record("stale", 0)).await;

        let fresh = profile.access().await.unwrap();

        assert_eq!(fresh.access, "access-2");
        assert_eq!(bodies.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn a_refresh_that_keeps_failing_gives_up() {
        let dir = tempfile::tempdir().unwrap();
        let (base, bodies) =
            token_server_with(|_| (500, r#"{"error":"server_error"}"#.to_string())).await;
        let (profile, store) = profile_with(dir.path(), &base, &record("stale", 0)).await;

        let error = profile.access().await.unwrap_err();

        assert!(error.message.contains("500"), "{}", error.message);
        assert_eq!(bodies.lock().unwrap().len(), REFRESH_RETRY_DELAYS.len() + 1);
        assert_eq!(store.load(P).await.unwrap().unwrap().access, "stale");
    }

    /// A refresh token the endpoint refuses is dead: no retry, and the user
    /// is told to sign in again.
    #[tokio::test]
    async fn a_rejected_refresh_token_asks_to_sign_in_again() {
        let replies: [fn(usize) -> (u16, String); 3] = [
            |_| {
                (
                    401,
                    r#"{"error":{"code":"refresh_token_expired","message":"expired"}}"#.into(),
                )
            },
            |_| (400, r#"{"error":"invalid_grant"}"#.into()),
            |_| (401, String::new()),
        ];
        for reply in replies {
            let dir = tempfile::tempdir().unwrap();
            let (base, bodies) = token_server_with(reply).await;
            let (profile, _) = profile_with(dir.path(), &base, &record("stale", 0)).await;

            let error = profile.access().await.unwrap_err();

            assert!(error.message.contains("Sign in again"), "{}", error.message);
            assert_eq!(bodies.lock().unwrap().len(), 1, "{}", error.message);
        }
    }

    /// Regression: a login with a dead stored sign-in answered "sign in
    /// again from /providers" — which the picker could not do while the
    /// record stayed on disk. A refused refresh token now falls through to
    /// the interactive login, which replaces the record.
    #[tokio::test]
    async fn a_dead_stored_sign_in_is_replaced_by_a_new_interactive_login() {
        let dir = tempfile::tempdir().unwrap();
        let paths = test_config(dir.path());
        // Request 1 refreshes the dead record and is refused; request 2 is
        // the code exchange of the interactive sign-in that follows. (The
        // server numbers its requests from 1.)
        let (base, bodies) = token_server_with(|index| match index {
            1 => (
                401,
                r#"{"error":{"code":"refresh_token_expired","message":"expired"}}"#.into(),
            ),
            _ => (
                200,
                r#"{"access_token":"access-fresh","refresh_token":"refresh-fresh","expires_in":3600}"#.into(),
            ),
        })
        .await;
        save_auth(&paths, P, &record("stale", 0)).await.unwrap();

        let (url_tx, mut url_rx) = tokio::sync::watch::channel(String::new());
        let login_paths = paths.clone();
        let endpoints = OAuthEndpoints::openai(Some(&base));
        let login = tokio::spawn(async move {
            login_reporting(
                &login_paths,
                P,
                &endpoints,
                move |url: &str| {
                    let _ = url_tx.send(url.to_string());
                },
                |_| Ok(()),
            )
            .await
        });

        // The interactive sign-in reports its authorize URL; its `state`
        // nonce is what the browser returns with the code.
        let url = match url_rx.changed().await {
            Ok(()) => url_rx.borrow_and_update().clone(),
            Err(_) => match login.await {
                Ok(Err(error)) => panic!("no authorize URL; the login ended: {error}"),
                outcome => panic!("no authorize URL; the login task ended with {outcome:?}"),
            },
        };
        let query = url.split_once('?').expect("a query").1;
        let state = form_urlencoded::parse(query.as_bytes())
            .find(|(key, _)| key == "state")
            .expect("a state nonce")
            .1
            .to_string();

        // The browser lands on the redirect with the state and a code.
        let mut browser = tokio::net::TcpStream::connect((REDIRECT_BIND_HOST, REDIRECT_PORT))
            .await
            .expect("the callback listener");
        browser
            .write_all(
                format!(
                    "GET {REDIRECT_PATH}?state={state}&code=fresh HTTP/1.1\r\nHost: {REDIRECT_PUBLIC_HOST}\r\nConnection: close\r\n\r\n"
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        drop(browser);

        let signed_in = login.await.unwrap().expect("a fresh sign-in");
        assert_eq!(signed_in.access, "access-fresh");
        let saved = load_auth(&paths, P)
            .await
            .unwrap()
            .expect("the record replaced");
        assert_eq!(
            (saved.access.as_str(), saved.refresh.as_str()),
            ("access-fresh", "refresh-fresh")
        );
        // One refused refresh, then one code exchange.
        assert_eq!(bodies.lock().unwrap().len(), 2);
    }

    /// A refresh that could not be completed (the network, a 5xx) stops the
    /// login instead of opening a browser: a later try may still work.
    #[tokio::test]
    async fn a_refresh_that_cannot_be_completed_does_not_start_a_browser_flow() {
        let dir = tempfile::tempdir().unwrap();
        let (base, _) = token_server_with(|_| (500, r#"{"error":"server_error"}"#.into())).await;
        let paths = test_config(dir.path());
        save_auth(&paths, P, &record("stale", 0)).await.unwrap();

        let (url_tx, mut url_rx) = tokio::sync::watch::channel(String::new());
        let error = login_reporting(
            &paths,
            P,
            &OAuthEndpoints::openai(Some(&base)),
            move |url: &str| {
                let _ = url_tx.send(url.to_string());
            },
            |_| Ok(()),
        )
        .await
        .unwrap_err();

        assert!(error.to_string().contains("could not refresh"), "{error}");
        assert!(
            url_rx.changed().await.is_err(),
            "no authorize URL: no browser flow started"
        );
    }

    /// Regression: a refresh answer without a new refresh token failed to
    /// parse, so the sign-in broke an hour in. The codex CLI keeps the
    /// stored refresh token and id token when the answer leaves them out.
    #[tokio::test]
    async fn a_refresh_without_a_new_refresh_token_keeps_the_stored_one() {
        let dir = tempfile::tempdir().unwrap();
        let (base, _) =
            token_server_with(|index| (200, format!(r#"{{"access_token":"access-{index}"}}"#)))
                .await;
        let mut stale = record("stale", 0);
        stale.id_token = Some("id-0".into());
        let (profile, store) = profile_with(dir.path(), &base, &stale).await;

        let fresh = profile.access().await.unwrap();

        assert_eq!(fresh.access, "access-1");
        let saved = store.load(P).await.unwrap().unwrap();
        assert_eq!(saved.refresh, "refresh-0");
        assert_eq!(saved.id_token.as_deref(), Some("id-0"));
        assert_eq!(saved.account_id.as_deref(), Some("acct_1"));
    }

    #[tokio::test]
    async fn a_good_token_is_used_without_a_request() {
        let dir = tempfile::tempdir().unwrap();
        let (base, bodies) = token_server().await;
        let (profile, _) =
            profile_with(dir.path(), &base, &record("good", now_unix() + 3600)).await;
        assert_eq!(profile.access().await.unwrap().access, "good");
        assert!(bodies.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn concurrent_callers_spend_a_rotating_refresh_token_once() {
        let dir = tempfile::tempdir().unwrap();
        let (base, bodies) = token_server().await;
        let (profile, _) = profile_with(dir.path(), &base, &record("stale", 0)).await;

        let calls: Vec<_> = (0..6)
            .map(|_| {
                let profile = profile.clone();
                tokio::spawn(async move { profile.access().await.unwrap().access })
            })
            .collect();
        for call in calls {
            assert_eq!(call.await.unwrap(), "access-1");
        }
        assert_eq!(
            bodies.lock().unwrap().len(),
            1,
            "one refresh for six callers"
        );
    }

    #[tokio::test]
    async fn a_rejected_token_is_replaced_once_however_many_callers_saw_the_401() {
        let dir = tempfile::tempdir().unwrap();
        let (base, bodies) = token_server().await;
        let (profile, _) =
            profile_with(dir.path(), &base, &record("rejected", now_unix() + 3600)).await;

        let calls: Vec<_> = (0..4)
            .map(|_| {
                let profile = profile.clone();
                tokio::spawn(
                    async move { profile.replace_rejected("rejected").await.unwrap().access },
                )
            })
            .collect();
        for call in calls {
            assert_eq!(call.await.unwrap(), "access-1");
        }
        assert_eq!(bodies.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn the_oauth_source_hands_out_a_bearer_token_with_its_account() {
        let dir = tempfile::tempdir().unwrap();
        let (base, bodies) = token_server().await;
        let (profile, _) = profile_with(dir.path(), &base, &record("tok", now_unix() + 3600)).await;
        let source = OAuthCredential::new(profile);

        assert!(source.availability().is_available());
        let Credential::Bearer { token, account_id } = source.credential().await.unwrap() else {
            panic!("a bearer token")
        };
        assert_eq!(token.expose(), "tok");
        assert_eq!(account_id.as_deref(), Some("acct_1"));

        // A 401 on that token gets a new one, and says so.
        let rejected = source.credential().await.unwrap();
        assert!(source.refresh(&rejected).await.unwrap());
        let Credential::Bearer { token, .. } = source.credential().await.unwrap() else {
            panic!("a bearer token")
        };
        assert_eq!(token.expose(), "access-1");
        assert_eq!(bodies.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_401_on_an_old_token_does_not_refresh_the_token_that_replaced_it() {
        let dir = tempfile::tempdir().unwrap();
        let (base, bodies) = token_server().await;
        let (profile, store) =
            profile_with(dir.path(), &base, &record("t1", now_unix() + 3600)).await;
        let source = OAuthCredential::new(profile);

        // Session A's request goes out with t1. Session B's request, after
        // a refresh elsewhere, goes out with t2.
        let a = source.credential().await.unwrap();
        store
            .save(P, &record("t2", now_unix() + 3600))
            .await
            .unwrap();
        let b = source.credential().await.unwrap();
        assert_ne!(a, b);

        // The endpoint rejects t1. t2 is good: no refresh token is spent.
        assert!(source.refresh(&a).await.unwrap(), "t2 is worth sending");
        assert!(bodies.lock().unwrap().is_empty(), "no refresh happened");
        assert_eq!(source.credential().await.unwrap(), b);

        // A rejection of t2 itself does refresh.
        assert!(source.refresh(&b).await.unwrap());
        assert_eq!(bodies.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn two_entries_on_one_sign_in_spend_a_refresh_token_once() {
        let dir = tempfile::tempdir().unwrap();
        let (base, bodies) = token_server().await;
        let (first, _) = profile_with(dir.path(), &base, &record("stale", 0)).await;
        // A second entry, for instance a gateway with its own base_url, opens
        // its own handle on the same auth.json.
        let second = Arc::new(OAuthProfile::new(
            Arc::new(FileOAuthStore(test_config(dir.path()))),
            P,
            OAuthEndpoints::openai(Some(&base)),
            &crate::kinds::HttpOptions::default(),
        ));

        let (a, b) = tokio::join!(first.access(), second.access());

        assert_eq!(a.unwrap().access, "access-1");
        assert_eq!(b.unwrap().access, "access-1");
        assert_eq!(
            bodies.lock().unwrap().len(),
            1,
            "the second entry reads the record the first one saved"
        );
    }

    #[tokio::test]
    async fn signing_in_again_refreshes_through_the_entrys_endpoint_and_the_shared_lock() {
        let dir = tempfile::tempdir().unwrap();
        let (base, bodies) = token_server().await;
        let (profile, store) = profile_with(dir.path(), &base, &record("stale", 0)).await;
        let paths = test_config(dir.path());
        let endpoints = OAuthEndpoints::openai(Some(&base));

        // A request and the sign-in meet with the same expired record. Before
        // the sign-in took the lock, both spent refresh-0.
        let (request, login) = tokio::join!(
            profile.access(),
            login_openai_reporting(&paths, P, &endpoints, |_| {})
        );

        assert_eq!(request.unwrap().access, "access-1");
        assert_eq!(login.unwrap().access, "access-1");
        assert_eq!(bodies.lock().unwrap().len(), 1, "one refresh, at the proxy");
        assert_eq!(store.load(P).await.unwrap().unwrap().access, "access-1");
    }

    #[tokio::test]
    async fn the_code_exchange_and_the_authorize_url_use_the_entrys_endpoints() {
        let (base, bodies) = token_server().await;
        let endpoints = OAuthEndpoints::openai(Some(&base));
        let pkce = generate_pkce();

        let tokens = exchange_code_for_tokens(&endpoints, "the-code", "http://localhost/cb", &pkce)
            .await
            .unwrap();
        assert_eq!(tokens.access_token, "access-1");
        let bodies = bodies.lock().unwrap().clone();
        assert_eq!(bodies.len(), 1, "the proxy got the exchange");
        assert!(
            bodies[0].contains("grant_type=authorization_code"),
            "{}",
            bodies[0]
        );
        assert!(bodies[0].contains("code=the-code"), "{}", bodies[0]);

        let url = build_authorize_url(&endpoints, "http://localhost/cb", &pkce, "st").unwrap();
        assert!(
            url.starts_with(&format!("{base}/oauth/authorize?")),
            "{url}"
        );
    }

    #[tokio::test]
    async fn no_sign_in_is_a_missing_credential_not_a_failure() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(FileOAuthStore(test_config(dir.path())));
        let profile = OAuthProfile::new(
            store,
            P,
            OAuthEndpoints::openai(None),
            &crate::kinds::HttpOptions::default(),
        );
        let source = OAuthCredential::new(Arc::new(profile));
        assert!(matches!(source.availability(), Availability::Missing(_)));
        assert!(source.credential().await.unwrap_err().missing);
    }

    #[tokio::test]
    async fn every_provider_keeps_its_own_login() {
        let dir = tempfile::tempdir().unwrap();
        let paths = test_config(dir.path());
        save_auth(&paths, "openai-chatgpt", &record("first", 5))
            .await
            .unwrap();
        save_auth(&paths, "other-oauth", &record("second", 6))
            .await
            .unwrap();
        assert_eq!(load_auth(&paths, P).await.unwrap().unwrap().access, "first");
        assert_eq!(
            load_auth(&paths, "other-oauth")
                .await
                .unwrap()
                .unwrap()
                .access,
            "second"
        );
        assert!(load_auth(&paths, "third").await.unwrap().is_none());
        let store = FileOAuthStore(paths);
        assert!(store.exists("other-oauth") && !store.exists("third"));
        assert_ne!(store.identity(P), store.identity("other-oauth"));
    }

    #[tokio::test]
    async fn a_refresh_keeps_the_name_of_the_sign_in_before_it() {
        let dir = tempfile::tempdir().unwrap();
        let paths = test_config(dir.path());
        save_auth_with_login_id(&paths, P, &record("a", 5), Some("flow"))
            .await
            .unwrap();
        save_auth(&paths, P, &record("b", 6)).await.unwrap();
        let stored = CredentialsFile::at(&paths.secrets_path).oauth(P).unwrap();
        assert_eq!(
            (stored.access.as_str(), stored.login_id.as_deref()),
            ("b", Some("flow"))
        );
    }

    #[tokio::test]
    async fn a_key_in_the_slot_is_not_a_login() {
        let dir = tempfile::tempdir().unwrap();
        let paths = test_config(dir.path());
        CredentialsFile::at(&paths.secrets_path)
            .set(P, StoredCredential::ApiKey { key: "k".into() })
            .unwrap();
        assert!(load_auth(&paths, P).await.unwrap().is_none());
        assert_eq!(
            openai_login_status(&paths, P).await,
            OpenAiLoginStatus::Missing
        );
    }
}
