//! Remote servers over streamable HTTP, with static headers and OAuth.
//!
//! Tokens and registered clients live in the `mcp` section of
//! `secrets.json` under the data dir, mode 0600, keyed by the server's
//! URL, beside the provider logins. A server with an `Authorization` header of its own
//! never falls back to OAuth: a `401` is reported as it is.
//!
//! Signing in is driven by the daemon and finished in the user's browser:
//! the daemon builds the authorization URL and listens on a loopback port
//! for the redirect. The client opens the URL, because the daemon may run on
//! another host, and a user without a browser there pastes the redirect URL
//! back.

use super::handler::Handler;
use super::launch::HttpTarget;
use rb_store::{JsonFile, layout};
use rmcp::service::{RoleClient, RunningService};
use rmcp::transport::StreamableHttpClientTransport;
use rmcp::transport::auth::{
    AuthClient, AuthError, AuthorizationManager, AuthorizationRequest, CredentialStore, OAuthState,
    StoredCredentials,
};
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use rmcp::{ClientLifecycleMode, ClientServiceExt};
use serde_json::Value;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Once};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::oneshot;

/// How long a sign-in may wait for the browser.
const LOGIN_LIMIT: Duration = Duration::from_secs(300);

/// The HTTP stack of the MCP transport brings no TLS provider of its own.
/// rustls uses ring everywhere else in this program.
fn install_tls_provider() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}

/// Why a connection failed.
pub(crate) struct ConnectError {
    pub message: String,
    /// The server wants the user to sign in.
    pub needs_auth: bool,
}

/// Connect to `target`, with stored tokens when there are some and the
/// entry sets no `Authorization` header.
pub(crate) async fn serve(
    handler: Handler,
    target: &HttpTarget,
    auth: Option<&Arc<AuthFile>>,
    lifecycle: ClientLifecycleMode,
) -> Result<RunningService<RoleClient, Handler>, ConnectError> {
    install_tls_provider();
    let mut headers = HashMap::new();
    for (name, value) in &target.headers {
        let name = http::HeaderName::try_from(name.as_str()).map_err(|e| ConnectError {
            message: format!("header {name:?}: {e}"),
            needs_auth: false,
        })?;
        let value = http::HeaderValue::try_from(value.as_str()).map_err(|e| ConnectError {
            message: format!("header {name}: {e}"),
            needs_auth: false,
        })?;
        headers.insert(name, value);
    }
    let has_authorization = headers.contains_key(&http::header::AUTHORIZATION);
    let config =
        StreamableHttpClientTransportConfig::with_uri(target.url.clone()).custom_headers(headers);
    let client = http_client().map_err(|message| ConnectError {
        message,
        needs_auth: false,
    })?;
    let manager = match auth {
        Some(file) if !has_authorization => file.manager(&target.url).await,
        _ => None,
    };
    let result = match manager {
        Some(manager) => {
            let transport = StreamableHttpClientTransport::with_client(
                AuthClient::new(client, manager),
                config,
            );
            handler.serve_with_lifecycle(transport, lifecycle).await
        }
        None => {
            let transport = StreamableHttpClientTransport::with_client(client, config);
            handler.serve_with_lifecycle(transport, lifecycle).await
        }
    };
    result.map_err(|e| {
        let needs_auth = e.is_authorization_required() && !has_authorization;
        ConnectError {
            message: if needs_auth {
                "the server wants you to sign in".to_string()
            } else {
                "HTTP connection failed".to_string()
            },
            needs_auth,
        }
    })
}

fn http_client() -> Result<reqwest::Client, String> {
    install_tls_provider();
    reqwest::Client::builder()
        .pool_max_idle_per_host(0)
        // Configured headers must not follow a redirect to another host.
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|e| format!("could not build the HTTP client: {e}"))
}

/// The MCP logins: the `mcp` section of `secrets.json`, keyed by the
/// server's URL. Each is the record rmcp keeps for the URL, tagged
/// `"type": "oauth"` like the provider logins beside it.
pub struct AuthFile {
    file: JsonFile,
}

impl AuthFile {
    pub fn new(path: impl Into<PathBuf>) -> Arc<Self> {
        Arc::new(Self {
            file: JsonFile::at(path, layout::SECRETS_FILE),
        })
    }

    fn read(&self, url: &str) -> Option<StoredCredentials> {
        let mut login: Value = self
            .file
            .read_at::<Option<Value>>(&[layout::CRED_MCP, url])?;
        if let Value::Object(fields) = &mut login {
            fields.remove("type");
        }
        serde_json::from_value(login)
            .inspect_err(
                |_| tracing::warn!(target: "rustbucket::mcp", "stored MCP tokens unreadable"),
            )
            .ok()
    }

    /// Whether tokens for `url` are stored.
    pub fn has(&self, url: &str) -> bool {
        self.read(url)
            .is_some_and(|stored| stored.token_response.is_some())
    }

    /// Forget the tokens of `url`.
    pub fn remove(&self, url: &str) -> std::io::Result<()> {
        self.file
            .change_at(&[layout::CRED_MCP, url], |login: &mut Option<Value>| {
                *login = None;
            })
    }

    fn write(&self, url: &str, credentials: &StoredCredentials) -> std::io::Result<()> {
        let mut login = serde_json::to_value(credentials).map_err(std::io::Error::other)?;
        if let Value::Object(fields) = &mut login {
            fields.insert("type".into(), "oauth".into());
        }
        self.file
            .change_at(&[layout::CRED_MCP, url], |slot: &mut Option<Value>| {
                *slot = Some(login);
            })
    }

    fn store(self: &Arc<Self>, url: &str) -> UrlStore {
        UrlStore {
            file: self.clone(),
            url: url.to_string(),
        }
    }

    /// An authorization manager for `url` holding its stored tokens, or
    /// `None` when none are stored.
    async fn manager(self: &Arc<Self>, url: &str) -> Option<AuthorizationManager> {
        if !self.has(url) {
            return None;
        }
        let mut manager = AuthorizationManager::new(url).await.ok()?;
        manager.set_credential_store(self.store(url));
        match manager.initialize_from_store().await {
            Ok(true) => Some(manager),
            Ok(false) => None,
            Err(_) => {
                tracing::warn!(target: "rustbucket::mcp", "stored MCP tokens unusable");
                None
            }
        }
    }
}

/// The tokens of one URL, as rmcp reads and writes them.
struct UrlStore {
    file: Arc<AuthFile>,
    url: String,
}

#[async_trait::async_trait]
impl CredentialStore for UrlStore {
    async fn load(&self) -> Result<Option<StoredCredentials>, AuthError> {
        Ok(self.file.read(&self.url))
    }

    async fn save(&self, credentials: StoredCredentials) -> Result<(), AuthError> {
        self.file
            .write(&self.url, &credentials)
            .map_err(|e| AuthError::InternalError(format!("saving MCP tokens: {e}")))
    }

    async fn clear(&self) -> Result<(), AuthError> {
        self.file
            .remove(&self.url)
            .map_err(|e| AuthError::InternalError(format!("clearing MCP tokens: {e}")))
    }
}

/// How a sign-in reaches the user and comes back.
pub struct LoginIo {
    /// Called once with the URL the user opens.
    pub show_url: Box<dyn Fn(String) + Send + Sync>,
    /// A redirect URL the user pasted, when the browser could not reach the
    /// loopback listener.
    pub pasted: oneshot::Receiver<String>,
}

/// Sign in to the server at `url` and store the tokens.
pub async fn login(
    file: &Arc<AuthFile>,
    url: &str,
    oauth: Option<&crate::config::OAuthSpec>,
    io: LoginIo,
) -> Result<(), String> {
    install_tls_provider();
    let port = oauth.and_then(|o| o.callback_port).unwrap_or(0);
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port))
        .await
        .map_err(|e| format!("could not listen for the sign-in redirect: {e}"))?;
    let port = listener.local_addr().map_err(|e| e.to_string())?.port();
    let redirect = format!("http://127.0.0.1:{port}/callback");
    let mut manager = AuthorizationManager::new(url)
        .await
        .map_err(|e| format!("sign-in: {e}"))?;
    manager.set_credential_store(file.store(url));
    let mut state = OAuthState::Unauthorized(manager);
    let mut request = AuthorizationRequest::new(redirect).with_client_name("rustbucket");
    if let Some(oauth) = oauth {
        if !oauth.scopes.is_empty() {
            request = request.with_scopes(oauth.scopes.clone());
        }
        if let Some(client_id) = &oauth.client_id {
            request = request.with_preregistered_client(client_id.clone());
        }
    }
    state
        .start_authorization(request)
        .await
        .map_err(|e| format!("sign-in: {e}"))?;
    let auth_url = state
        .get_authorization_url()
        .await
        .map_err(|e| format!("sign-in: {e}"))?;
    if !auth_url.starts_with("https://") && !auth_url.starts_with("http://") {
        return Err(format!(
            "the server gave a sign-in URL rustbucket will not open: {auth_url}"
        ));
    }
    (io.show_url)(auth_url);
    let callback = tokio::time::timeout(LOGIN_LIMIT, async {
        tokio::select! {
            redirect = wait_for_redirect(&listener, port) => redirect,
            pasted = io.pasted => pasted.map_err(|_| "sign-in abandoned".to_string()),
        }
    })
    .await
    .map_err(|_| "sign-in took longer than 5 minutes".to_string())??;
    state
        .handle_callback_url(&callback)
        .await
        .map_err(|e| format!("sign-in: {e}"))
}

/// The first request to the loopback listener that carries an OAuth answer,
/// as a full URL.
async fn wait_for_redirect(
    listener: &tokio::net::TcpListener,
    port: u16,
) -> Result<String, String> {
    loop {
        let (mut stream, _) = listener.accept().await.map_err(|e| e.to_string())?;
        let mut buffer = vec![0u8; 8192];
        let read = stream.read(&mut buffer).await.unwrap_or(0);
        let request = String::from_utf8_lossy(&buffer[..read]).into_owned();
        let Some(path) = request_path(&request) else {
            continue;
        };
        if !path.contains("code=") && !path.contains("error=") {
            let _ = stream
                .write_all(b"HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\n\r\n")
                .await;
            continue;
        }
        let body =
            "<html><body>Signed in. You can close this tab and return to rustbucket.</body></html>";
        let response = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: text/html\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = stream.write_all(response.as_bytes()).await;
        return Ok(format!("http://127.0.0.1:{port}{path}"));
    }
}

/// The path of an HTTP `GET` request line.
fn request_path(request: &str) -> Option<&str> {
    let line = request.lines().next()?;
    let mut words = line.split_whitespace();
    (words.next()? == "GET").then_some(())?;
    words.next()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_request_path_comes_from_a_get_line() {
        assert_eq!(
            request_path("GET /callback?code=a&state=b HTTP/1.1\r\nHost: x\r\n"),
            Some("/callback?code=a&state=b")
        );
        assert_eq!(request_path("POST /x HTTP/1.1"), None);
        assert_eq!(request_path(""), None);
    }

    #[tokio::test]
    async fn the_listener_hands_back_the_redirect_and_ignores_other_requests() {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let port = listener.local_addr().unwrap().port();
        let browser = tokio::spawn(async move {
            for path in ["/favicon.ico", "/callback?code=abc&state=xyz"] {
                let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
                    .await
                    .unwrap();
                stream
                    .write_all(format!("GET {path} HTTP/1.1\r\nHost: x\r\n\r\n").as_bytes())
                    .await
                    .unwrap();
                let mut reply = String::new();
                let _ = stream.read_to_string(&mut reply).await;
            }
        });
        let url = wait_for_redirect(&listener, port).await.unwrap();
        assert_eq!(
            url,
            format!("http://127.0.0.1:{port}/callback?code=abc&state=xyz")
        );
        browser.await.unwrap();
    }

    #[tokio::test]
    async fn tokens_are_kept_per_url_in_a_private_file() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("secrets.json");
        let file = AuthFile::new(&path);
        let store = file.store("https://a/mcp");
        assert!(store.load().await.unwrap().is_none());
        store
            .save(StoredCredentials::new(
                "client-1".into(),
                None,
                vec![],
                None,
            ))
            .await
            .unwrap();
        assert_eq!(store.load().await.unwrap().unwrap().client_id, "client-1");
        assert!(file.store("https://b/mcp").load().await.unwrap().is_none());
        // A client registration without tokens is not a sign-in.
        assert!(!file.has("https://a/mcp"));
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        store.clear().await.unwrap();
        assert!(store.load().await.unwrap().is_none());
    }

    #[tokio::test]
    async fn logins_sit_in_the_mcp_section_beside_the_provider_logins() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("secrets.json");
        std::fs::write(
            &path,
            r#"{"providers":{"zai":{"type":"api_key","key":"k"}}}"#,
        )
        .unwrap();
        let file = AuthFile::new(&path);
        file.store("https://a/mcp")
            .save(StoredCredentials::new(
                "client-1".into(),
                None,
                vec![],
                None,
            ))
            .await
            .unwrap();
        let all: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(all["providers"]["zai"]["key"], "k", "{all}");
        assert_eq!(all["mcp"]["https://a/mcp"]["type"], "oauth");
        assert_eq!(all["mcp"]["https://a/mcp"]["client_id"], "client-1");
        // The tag is not part of the record rmcp reads back.
        let back = file.store("https://a/mcp").load().await.unwrap().unwrap();
        assert_eq!(back.client_id, "client-1");
        file.remove("https://a/mcp").unwrap();
        assert!(file.store("https://a/mcp").load().await.unwrap().is_none());
    }

    #[test]
    fn the_http_client_builds_with_the_ring_provider() {
        http_client().expect("client");
    }
}
