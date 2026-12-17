//! HTTP plumbing shared by the streaming drivers.

use crate::error::ProviderError;
use crate::tls::ClientTls;
use std::time::Duration;

/// Longest wait for the TCP and TLS handshake of one attempt.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);

/// Interval of TCP keep-alive probes on a streaming connection. A model can
/// go quiet for minutes while it reasons, and idle connections get dropped
/// by NAT boxes and load balancers on the way.
const TCP_KEEPALIVE: Duration = Duration::from_secs(60);

/// Longest wait for the body of an error response. Error bodies are a few
/// hundred bytes. A server that stalls while sending one should not hang the
/// turn.
const ERROR_BODY_TIMEOUT: Duration = Duration::from_secs(10);

/// Transport settings every driver's streaming request shares.
#[derive(Clone, Copy, Debug, Default)]
pub struct StreamOptions {
    /// Longest silence tolerated while waiting for the response head or for
    /// the next bytes of the stream. `None` waits forever.
    pub idle_timeout: Option<Duration>,
}

impl StreamOptions {
    /// These options with the request's own idle timeout in place of the
    /// driver's, when the request states one. Zero waits forever.
    pub fn for_request(self, limits: &TransportLimits) -> Self {
        match limits.stream_idle_timeout_secs {
            Some(secs) => Self {
                idle_timeout: (secs > 0).then(|| Duration::from_secs(secs)),
            },
            None => self,
        }
    }
}

/// The transport limits a user states for one provider or one model. A field
/// left `None` defers to the layer below: model, then provider, then the
/// global `rb.opt.transport`, then the built-in default. Carried on each
/// request, so a driver built once applies the limits of whichever model the
/// request names.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
pub struct TransportLimits {
    /// Retries after the first attempt. Zero disables retrying.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_retries: Option<u32>,
    /// Maximum delay between streaming request retries, in seconds. This
    /// caps both exponential backoff and a provider's Retry-After hint.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_retry_delay_secs: Option<u64>,
    /// Seconds of silence tolerated before the request is abandoned. Zero
    /// waits forever.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stream_idle_timeout_secs: Option<u64>,
}

impl TransportLimits {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    /// `self` with the fields `lower` states filling the ones it leaves open.
    pub fn or(self, lower: Self) -> Self {
        Self {
            max_retries: self.max_retries.or(lower.max_retries),
            max_retry_delay_secs: self.max_retry_delay_secs.or(lower.max_retry_delay_secs),
            stream_idle_timeout_secs: self
                .stream_idle_timeout_secs
                .or(lower.stream_idle_timeout_secs),
        }
    }

    /// The names of the fields a table may state.
    pub const FIELDS: &'static [&'static str] = &[
        "max_retries",
        "max_retry_delay_secs",
        "stream_idle_timeout_secs",
    ];

    /// The limits the environment states: `RUSTBUCKET_MAX_RETRIES`,
    /// `RUSTBUCKET_MAX_RETRY_DELAY_SECS` and
    /// `RUSTBUCKET_STREAM_IDLE_TIMEOUT_SECS`. A variable wins only when it
    /// parses. One that is set but does not parse is skipped, with one
    /// warning for the life of the process.
    pub fn from_env() -> Self {
        Self::from_vars(
            |name| std::env::var_os(name),
            |name, value| {
                static WARNED: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
                let mut warned = WARNED.lock().unwrap_or_else(|e| e.into_inner());
                if !warned.iter().any(|w| w == name) {
                    warned.push(name.to_string());
                    tracing::warn!(
                        variable = name,
                        value,
                        "{name} is not a non-negative integer; ignoring it"
                    );
                }
            },
        )
    }

    /// [`Self::from_env`] over `get`, calling `reject(name, value)` for each
    /// variable that is set and does not parse.
    pub fn from_vars(
        get: impl Fn(&str) -> Option<std::ffi::OsString>,
        reject: impl Fn(&str, &str),
    ) -> Self {
        let read = |name: &str| -> Option<u64> {
            let raw = get(name)?;
            let text = raw.to_string_lossy();
            match text.trim().parse::<u64>() {
                Ok(n) => Some(n),
                Err(_) => {
                    reject(name, &text);
                    None
                }
            }
        };
        Self {
            max_retries: read("RUSTBUCKET_MAX_RETRIES").and_then(|n| u32::try_from(n).ok()),
            max_retry_delay_secs: read("RUSTBUCKET_MAX_RETRY_DELAY_SECS"),
            stream_idle_timeout_secs: read("RUSTBUCKET_STREAM_IDLE_TIMEOUT_SECS"),
        }
    }
}

/// HTTP client for streaming model requests.
///
/// It carries no retry middleware on purpose. Retries of model requests
/// belong to [`super::retry::RetryingProvider`], which also covers failures
/// that arrive after a `200` and honors `retry-after`. A second retry layer
/// underneath would multiply the attempts.
pub fn streaming_client(tls: &ClientTls) -> reqwest::Client {
    tls.apply(reqwest::Client::builder())
        .connect_timeout(CONNECT_TIMEOUT)
        .tcp_keepalive(TCP_KEEPALIVE)
        .build()
        // Fails only when the TLS backend cannot start, where
        // `reqwest::Client::new()` panics as well. `ClientTls::load` built
        // a client with the same certificate already.
        .expect("failed to build the HTTP client")
}

/// Send a streaming request and wait for the response head. A transport
/// failure or a silent server comes back as a classified error.
pub async fn send_request(
    provider: &str,
    request: reqwest::RequestBuilder,
    options: StreamOptions,
) -> Result<reqwest::Response, ProviderError> {
    let pending = request.send();
    let result = match options.idle_timeout {
        Some(idle) => tokio::time::timeout(idle, pending)
            .await
            .map_err(|_| ProviderError::idle_timeout(provider, idle))?,
        None => pending.await,
    };
    result.map_err(|error| {
        tracing::error!(provider, error = %error, "provider request failed to send");
        ProviderError::from_transport(provider, error)
    })
}

/// Pass a 2xx response through. Anything else becomes a classified error
/// carrying the server's message and its `retry-after` hint.
pub async fn ensure_success(
    provider: &str,
    response: reqwest::Response,
) -> Result<reqwest::Response, ProviderError> {
    let status = response.status();
    tracing::info!(provider, status = %status, "provider response status");
    if status.is_success() {
        return Ok(response);
    }
    let headers = response.headers().clone();
    let body = tokio::time::timeout(ERROR_BODY_TIMEOUT, response.text())
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or_default();
    tracing::error!(provider, status = %status, body_bytes = body.len(), "provider returned an error status");
    Err(ProviderError::from_status(
        provider, status, &headers, &body,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::ProviderErrorKind;

    #[test]
    fn limits_fall_back_field_by_field() {
        let model = TransportLimits {
            max_retries: Some(6),
            max_retry_delay_secs: Some(15),
            stream_idle_timeout_secs: None,
        };
        let provider = TransportLimits {
            max_retries: Some(2),
            max_retry_delay_secs: Some(20),
            stream_idle_timeout_secs: Some(120),
        };
        assert_eq!(
            model.or(provider),
            TransportLimits {
                max_retries: Some(6),
                max_retry_delay_secs: Some(15),
                stream_idle_timeout_secs: Some(120)
            }
        );
        assert_eq!(TransportLimits::default().or(provider), provider);
    }

    #[test]
    fn a_requests_idle_timeout_replaces_the_drivers_only_when_it_states_one() {
        let driver = StreamOptions {
            idle_timeout: Some(Duration::from_secs(600)),
        };
        let none = TransportLimits::default();
        assert_eq!(
            driver.for_request(&none).idle_timeout,
            Some(Duration::from_secs(600))
        );
        let long = TransportLimits {
            stream_idle_timeout_secs: Some(1800),
            ..none
        };
        assert_eq!(
            driver.for_request(&long).idle_timeout,
            Some(Duration::from_secs(1800))
        );
        let forever = TransportLimits {
            stream_idle_timeout_secs: Some(0),
            ..none
        };
        assert_eq!(driver.for_request(&forever).idle_timeout, None);
    }

    /// A server that accepts the connection and then says nothing must not
    /// hang the request: the idle timeout covers the wait for the response
    /// head too.
    #[tokio::test]
    async fn silent_server_trips_the_idle_timeout_before_headers() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            // Hold the socket open without ever answering.
            let _conn = listener.accept().await;
            std::future::pending::<()>().await;
        });

        let options = StreamOptions {
            idle_timeout: Some(Duration::from_millis(100)),
        };
        let error = send_request(
            "Test",
            streaming_client(&ClientTls::default()).post(format!("http://{addr}/")),
            options,
        )
        .await
        .expect_err("a silent server must time out");
        server.abort();
        assert_eq!(error.kind, ProviderErrorKind::IdleTimeout);
    }

    #[tokio::test]
    async fn refused_connection_is_a_transient_connection_error() {
        // Bind then drop to get a port nothing listens on.
        let addr = {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            listener.local_addr().unwrap()
        };
        let error = send_request(
            "Test",
            streaming_client(&ClientTls::default()).post(format!("http://{addr}/")),
            StreamOptions::default(),
        )
        .await
        .expect_err("nothing is listening");
        assert_eq!(error.kind, ProviderErrorKind::Connection);
        assert!(error.kind.is_transient());
        assert!(error.message.starts_with("connection to Test failed"));
    }
}

#[cfg(test)]
mod env_tests {
    use super::TransportLimits;
    use std::cell::RefCell;

    fn read(value: &'static str) -> (TransportLimits, Vec<String>) {
        let rejected = RefCell::new(Vec::new());
        let limits = TransportLimits::from_vars(
            |name| (name == "RUSTBUCKET_MAX_RETRIES").then(|| value.into()),
            |name, _| rejected.borrow_mut().push(name.to_string()),
        );
        (limits, rejected.into_inner())
    }

    #[test]
    fn an_environment_variable_counts_only_when_it_parses() {
        assert_eq!(read("3").0.max_retries, Some(3));
        assert_eq!(read("0").0.max_retries, Some(0));
        for bad in ["abc", "-1", "", "99999999999"] {
            let (limits, rejected) = read(bad);
            assert_eq!(limits.max_retries, None, "{bad}");
            if bad != "99999999999" {
                assert_eq!(rejected, ["RUSTBUCKET_MAX_RETRIES"], "{bad}");
            }
        }
    }
}
