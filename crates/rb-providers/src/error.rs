//! Typed provider failures.
//!
//! Drivers classify what went wrong. The retry layer ([`super::retry`])
//! decides whether a failure is worth another attempt. The error still
//! travels as an `anyhow::Error`, so callers that only need the message are
//! unaffected and callers that care can `downcast_ref::<ProviderError>()`.

use rb_schema::event::RetryCause;
use reqwest::StatusCode;
use reqwest::header::HeaderMap;
use serde_json::Value;
use std::time::Duration;

/// Longest slice of a response body quoted in an error message.
const ERROR_BODY_CHARS: usize = 500;

/// What kind of failure a provider request hit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProviderErrorKind {
    /// The provider throttled the request (HTTP 429 or an in-stream
    /// rate-limit error).
    RateLimited,
    /// The provider is shedding load (HTTP 529 or an in-stream overloaded
    /// error).
    Overloaded,
    /// The provider failed on its side (5xx, 408, 409).
    Server,
    /// The transport failed: connect error, reset, body read error, or a
    /// stream that ended before the response was complete.
    Connection,
    /// The provider sent nothing for longer than the idle timeout.
    IdleTimeout,
    /// The endpoint rejected the credential (401 or 403, or an in-stream
    /// authentication error). Sending the same key again cannot help.
    Auth,
    /// A retry cannot fix this: bad request, context overflow.
    Fatal,
}

impl ProviderErrorKind {
    /// Whether sending the same request again can reasonably succeed.
    ///
    /// An idle timeout is deliberately not transient: the user already
    /// waited the whole timeout, so the failure is reported instead of
    /// silently spending the same wait again.
    pub fn is_transient(self) -> bool {
        self.retry_cause().is_some()
    }

    /// The cause a retry of this failure reports, or `None` when the
    /// failure is never retried.
    pub fn retry_cause(self) -> Option<RetryCause> {
        match self {
            Self::RateLimited => Some(RetryCause::RateLimited),
            Self::Overloaded => Some(RetryCause::Overloaded),
            Self::Server => Some(RetryCause::Server),
            Self::Connection => Some(RetryCause::Connection),
            Self::IdleTimeout | Self::Auth | Self::Fatal => None,
        }
    }
}

/// A classified provider failure.
#[derive(Clone, Debug)]
pub struct ProviderError {
    pub kind: ProviderErrorKind,
    /// One line, shown to the user as is.
    pub message: String,
    /// How long the provider asked the client to wait before retrying.
    pub retry_after: Option<Duration>,
    /// The provider's error code or the HTTP status said the request is too
    /// large for the context window. Some of these refusals carry a message
    /// that never names the cause, so the wording check alone misses them.
    pub context_overflow: bool,
    /// The HTTP status of the response this error came from, when there was
    /// one. An in-stream error or a transport failure has none.
    pub status: Option<u16>,
}

impl std::fmt::Display for ProviderError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ProviderError {}

impl ProviderError {
    pub fn new(kind: ProviderErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            retry_after: None,
            context_overflow: false,
            status: None,
        }
    }

    /// Classify a non-2xx HTTP response. `provider` names the provider in
    /// the message.
    pub fn from_status(
        provider: &str,
        status: StatusCode,
        headers: &HeaderMap,
        body: &str,
    ) -> Self {
        let code = status.as_u16();
        let error = json_error_object(body);
        // A spent usage allowance answers 429 like a rate limit does, but it
        // comes back in hours, not seconds. Retrying would only delay
        // telling the user.
        let exhausted =
            status == StatusCode::TOO_MANY_REQUESTS && error.as_ref().is_some_and(quota_exhausted);
        let kind = if exhausted {
            ProviderErrorKind::Fatal
        } else {
            kind_for_status(status)
        };
        let headline = match kind {
            _ if exhausted => format!("{provider} usage limit reached (HTTP {code})"),
            ProviderErrorKind::RateLimited => {
                format!("{provider} rate limit reached (HTTP {code})")
            }
            ProviderErrorKind::Overloaded => format!("{provider} is overloaded (HTTP {code})"),
            ProviderErrorKind::Server => format!("{provider} server error (HTTP {code})"),
            _ => format!("{provider} returned HTTP {code}"),
        };
        let detail = error_detail(body);
        let message = if detail.is_empty() {
            headline
        } else {
            format!("{headline}: {detail}")
        };
        let context_overflow = status == StatusCode::PAYLOAD_TOO_LARGE
            || ["type", "code"]
                .iter()
                .filter_map(|field| error.as_ref()?.get(*field)?.as_str())
                .any(is_overflow_code);
        Self {
            kind,
            message,
            retry_after: parse_retry_after(headers).or_else(|| error.as_ref().and_then(reset_hint)),
            context_overflow,
            status: Some(code),
        }
    }

    /// A transport failure: the request never got a response, or the
    /// response body broke off.
    pub fn from_transport(provider: &str, error: reqwest::Error) -> Self {
        // The URL adds nothing the user needs and makes the line long.
        let error = error.without_url();
        Self::new(
            ProviderErrorKind::Connection,
            format!("connection to {provider} failed: {}", error_chain(&error)),
        )
    }

    /// The provider went silent for the whole idle timeout.
    pub fn idle_timeout(provider: &str, idle: Duration) -> Self {
        Self::new(
            ProviderErrorKind::IdleTimeout,
            format!(
                "no data from {provider} for {}s, so the request was abandoned \
                 (limit: `rb.opt.transport.stream_idle_timeout_secs`)",
                idle.as_secs_f64()
            ),
        )
    }

    /// The stream closed cleanly before the provider signalled the end of
    /// the response. Without this check a dropped connection would pass for
    /// a short, finished reply.
    pub fn incomplete_stream(provider: &str) -> Self {
        Self::new(
            ProviderErrorKind::Connection,
            format!("the stream from {provider} ended before the response was complete"),
        )
    }

    /// Do not echo the payload or retry a protocol mismatch. A broken
    /// delta may have arrived in the middle of tool arguments.
    pub(crate) fn malformed_stream(provider: &str) -> Self {
        Self::new(
            ProviderErrorKind::Fatal,
            format!("the stream from {provider} contained a malformed data event"),
        )
    }

    /// Classify an error object a provider sent inside the stream. `code` is
    /// the provider's machine-readable error type or code.
    pub fn from_stream_error(code: Option<&str>, message: String) -> Self {
        let mut error = Self::new(kind_for_error_code(code), message);
        error.context_overflow = code.is_some_and(is_overflow_code);
        error
    }

    /// Whether the provider refused the request because the prompt does not
    /// fit the model's context window. Shortening the conversation can fix
    /// that, so the turn loop compacts and sends again.
    ///
    /// APIs report it as an ordinary bad request, so the signal is the
    /// provider's error code or HTTP 413 where it sends one, and otherwise
    /// the wording of the message, which quotes the provider's own text.
    pub fn is_context_overflow(&self) -> bool {
        if self.kind != ProviderErrorKind::Fatal {
            return false;
        }
        if self.context_overflow {
            return true;
        }
        let message = self.message.to_ascii_lowercase();
        CONTEXT_OVERFLOW_PHRASES
            .iter()
            .any(|phrase| message.contains(phrase))
    }
}

/// Wording providers use when a prompt is longer than the context window.
/// Rate limits on tokens per minute also talk about tokens, but they come
/// back as HTTP 429 and never reach this check.
const CONTEXT_OVERFLOW_PHRASES: &[&str] = &[
    // OpenAI chat completions: the error code, and "This model's maximum
    // context length is N tokens".
    "context_length_exceeded",
    "maximum context length",
    // OpenAI Responses: "Your input exceeds the context window of this model".
    "exceeds the context window",
    "exceeds the model's context window",
    // Anthropic: "prompt is too long: 210000 tokens > 200000 maximum".
    "prompt is too long",
    // Anthropic, when the prompt fits but prompt plus `max_tokens` does not:
    // "input length and `max_tokens` exceed context limit: N + M > W".
    "exceed context limit",
    // Bedrock and several OpenAI-compatible servers.
    "input is too long",
    "too many input tokens",
    "reduce the length of the messages",
    // z.ai and other OpenAI-compatible servers.
    "prompt exceeds max length",
    "context length exceeded",
];

/// Error codes that mean the request is too large. Anthropic's request body
/// limit (`request_too_large`, HTTP 413) only a long history reaches.
fn is_overflow_code(code: &str) -> bool {
    matches!(code, "context_length_exceeded" | "request_too_large")
}

/// Whether `error`, or an error it wraps, is a provider's refusal of a
/// prompt that does not fit the context window.
pub fn is_context_overflow(error: &anyhow::Error) -> bool {
    error
        .chain()
        .filter_map(|cause| cause.downcast_ref::<ProviderError>())
        .any(ProviderError::is_context_overflow)
}

fn kind_for_status(status: StatusCode) -> ProviderErrorKind {
    match status.as_u16() {
        429 => ProviderErrorKind::RateLimited,
        // Anthropic's "overloaded_error".
        529 => ProviderErrorKind::Overloaded,
        // Request timeout and lock conflict: the request itself is fine.
        408 | 409 => ProviderErrorKind::Server,
        500..=599 => ProviderErrorKind::Server,
        // The credential was refused: not a bad request.
        401 | 403 => ProviderErrorKind::Auth,
        _ => ProviderErrorKind::Fatal,
    }
}

/// Map a provider's in-stream error type/code to a kind. Unknown codes are
/// fatal: retrying an error nobody recognises only delays the report.
fn kind_for_error_code(code: Option<&str>) -> ProviderErrorKind {
    let Some(code) = code else {
        return ProviderErrorKind::Fatal;
    };
    let code = code.to_ascii_lowercase();
    if code.contains("rate_limit") || code == "slow_down" {
        ProviderErrorKind::RateLimited
    } else if code.contains("overloaded") {
        ProviderErrorKind::Overloaded
    } else if code == "api_error" || code.contains("server_error") || code.contains("timeout") {
        ProviderErrorKind::Server
    } else if code.contains("authentication")
        || code.contains("invalid_api_key")
        || code == "permission_error"
    {
        ProviderErrorKind::Auth
    } else {
        ProviderErrorKind::Fatal
    }
}

/// Read the wait a provider asked for from `retry-after-ms` or
/// `retry-after`. Only the delta-seconds form of `retry-after` is
/// understood. The HTTP-date form is ignored and the caller falls back to
/// its own backoff.
pub(crate) fn parse_retry_after(headers: &HeaderMap) -> Option<Duration> {
    let number = |name: &str| -> Option<f64> {
        headers
            .get(name)?
            .to_str()
            .ok()?
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|n| n.is_finite() && *n >= 0.0)
    };
    if let Some(ms) = number("retry-after-ms") {
        return Duration::try_from_secs_f64(ms / 1000.0).ok();
    }
    number("retry-after").and_then(|secs| Duration::try_from_secs_f64(secs).ok())
}

/// The `error` object of a JSON error body, when there is one.
fn json_error_object(body: &str) -> Option<Value> {
    let mut value = serde_json::from_str::<Value>(body.trim()).ok()?;
    let error = value.get_mut("error")?.take();
    error.is_object().then_some(error)
}

/// Error names that mean the account's allowance is spent, as opposed to a
/// short-lived rate limit. They are the ones the ChatGPT backend and the
/// OpenAI API send with a 429, as classified by the Codex CLI.
const QUOTA_ERRORS: &[&str] = &[
    "usage_limit_reached",
    "usage_not_included",
    "insufficient_quota",
    "credit_balance_exhausted",
    "organization_spend_limit_exceeded",
    "project_spend_limit_exceeded",
    "organization_usage_limit_exceeded",
];

fn quota_exhausted(error: &Value) -> bool {
    ["type", "code"]
        .iter()
        .filter_map(|field| error.get(*field).and_then(Value::as_str))
        .any(|name| QUOTA_ERRORS.contains(&name))
}

/// When the error body itself says how long until the limit resets
/// (`resets_in_seconds`, or `resets_at` as a Unix timestamp), read it the
/// way a `retry-after` header would be read.
fn reset_hint(error: &Value) -> Option<Duration> {
    if let Some(secs) = error.get("resets_in_seconds").and_then(Value::as_f64) {
        return Duration::try_from_secs_f64(secs).ok();
    }
    let resets_at = error.get("resets_at").and_then(Value::as_u64)?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_secs();
    Some(Duration::from_secs(resets_at.saturating_sub(now)))
}

/// The human-readable part of an error response body: the JSON error
/// message when there is one, otherwise the start of the raw body.
fn error_detail(body: &str) -> String {
    let body = body.trim();
    if let Ok(value) = serde_json::from_str::<Value>(body)
        && let Some(message) = json_error_message(&value)
    {
        return message;
    }
    body.chars().take(ERROR_BODY_CHARS).collect()
}

/// Find the message in the error shapes providers use:
/// `{"error": {"message": …}}`, `{"error": "…"}`, `{"message": …}`,
/// `{"detail": …}`.
fn json_error_message(value: &Value) -> Option<String> {
    let text = |v: &Value| v.as_str().filter(|s| !s.is_empty()).map(str::to_string);
    if let Some(error) = value.get("error") {
        if let Some(message) = error.get("message").and_then(text) {
            return Some(message);
        }
        if let Some(message) = text(error) {
            return Some(message);
        }
    }
    value
        .get("message")
        .and_then(text)
        .or_else(|| value.get("detail").and_then(text))
}

/// Render an error with its causes. `reqwest` keeps the useful part
/// ("connection reset by peer") in the source chain, not in the top-level
/// message.
pub(crate) fn error_chain(error: &dyn std::error::Error) -> String {
    let mut out = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        let cause_text = cause.to_string();
        if !out.contains(&cause_text) {
            out.push_str(": ");
            out.push_str(&cause_text);
        }
        source = cause.source();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use reqwest::header::HeaderValue;

    fn headers(pairs: &[(&'static str, &'static str)]) -> HeaderMap {
        let mut map = HeaderMap::new();
        for (name, value) in pairs {
            map.insert(*name, HeaderValue::from_static(value));
        }
        map
    }

    #[test]
    fn status_classification_separates_transient_from_fatal() {
        let kind = |code: u16| {
            ProviderError::from_status(
                "Test",
                StatusCode::from_u16(code).unwrap(),
                &HeaderMap::new(),
                "",
            )
            .kind
        };
        assert_eq!(kind(429), ProviderErrorKind::RateLimited);
        assert_eq!(kind(529), ProviderErrorKind::Overloaded);
        assert_eq!(kind(500), ProviderErrorKind::Server);
        assert_eq!(kind(502), ProviderErrorKind::Server);
        assert_eq!(kind(503), ProviderErrorKind::Server);
        assert_eq!(kind(408), ProviderErrorKind::Server);
        assert_eq!(kind(400), ProviderErrorKind::Fatal);
        assert_eq!(kind(401), ProviderErrorKind::Auth);
        assert_eq!(kind(403), ProviderErrorKind::Auth);
        assert_eq!(kind(404), ProviderErrorKind::Fatal);

        for transient in [429, 529, 500, 503] {
            assert!(kind(transient).is_transient(), "{transient} should retry");
        }
        for fatal in [400, 401, 403, 404, 413] {
            assert!(!kind(fatal).is_transient(), "{fatal} must not retry");
        }
        assert!(!ProviderErrorKind::IdleTimeout.is_transient());
    }

    #[test]
    fn status_error_quotes_the_json_error_message() {
        let err = ProviderError::from_status(
            "Anthropic",
            StatusCode::from_u16(529).unwrap(),
            &HeaderMap::new(),
            r#"{"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}"#,
        );
        assert_eq!(
            err.message,
            "Anthropic is overloaded (HTTP 529): Overloaded"
        );
    }

    #[test]
    fn status_error_falls_back_to_the_raw_body() {
        let err = ProviderError::from_status(
            "api.example.test",
            StatusCode::BAD_GATEWAY,
            &HeaderMap::new(),
            "<html>bad gateway</html>",
        );
        assert_eq!(
            err.message,
            "api.example.test server error (HTTP 502): <html>bad gateway</html>"
        );
        let empty = ProviderError::from_status(
            "api.example.test",
            StatusCode::BAD_GATEWAY,
            &HeaderMap::new(),
            "",
        );
        assert_eq!(empty.message, "api.example.test server error (HTTP 502)");
    }

    #[test]
    fn retry_after_reads_seconds_and_milliseconds() {
        assert_eq!(
            parse_retry_after(&headers(&[("retry-after", "7")])),
            Some(Duration::from_secs(7))
        );
        assert_eq!(
            parse_retry_after(&headers(&[("retry-after", "1.5")])),
            Some(Duration::from_millis(1500))
        );
        // The millisecond header is more precise and wins.
        assert_eq!(
            parse_retry_after(&headers(&[("retry-after", "7"), ("retry-after-ms", "250")])),
            Some(Duration::from_millis(250))
        );
    }

    #[test]
    fn retry_after_ignores_what_it_cannot_parse() {
        assert_eq!(parse_retry_after(&HeaderMap::new()), None);
        assert_eq!(
            parse_retry_after(&headers(&[(
                "retry-after",
                "Wed, 21 Oct 2015 07:28:00 GMT"
            )])),
            None
        );
        assert_eq!(parse_retry_after(&headers(&[("retry-after", "-3")])), None);
        assert_eq!(parse_retry_after(&headers(&[("retry-after", "NaN")])), None);
    }

    #[test]
    fn retry_after_is_carried_on_the_error() {
        let err = ProviderError::from_status(
            "Test",
            StatusCode::TOO_MANY_REQUESTS,
            &headers(&[("retry-after", "12")]),
            "",
        );
        assert_eq!(err.retry_after, Some(Duration::from_secs(12)));
    }

    /// The ChatGPT backend reports a spent subscription window as a 429
    /// whose body names the limit and when it resets. That is not a
    /// transient rate limit, and the reset time is the useful part.
    #[test]
    fn spent_usage_allowance_is_fatal_and_carries_the_reset_time() {
        let err = ProviderError::from_status(
            "OpenAI",
            StatusCode::TOO_MANY_REQUESTS,
            &HeaderMap::new(),
            r#"{"error":{"type":"usage_limit_reached","message":"The usage limit has been reached","resets_in_seconds":11100}}"#,
        );
        assert_eq!(err.kind, ProviderErrorKind::Fatal);
        assert!(!err.kind.is_transient());
        assert_eq!(err.retry_after, Some(Duration::from_secs(11_100)));
        assert_eq!(
            err.message,
            "OpenAI usage limit reached (HTTP 429): The usage limit has been reached"
        );

        // `resets_at` is an absolute Unix time.
        let in_an_hour = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
            + 3600;
        let err = ProviderError::from_status(
            "OpenAI",
            StatusCode::TOO_MANY_REQUESTS,
            &HeaderMap::new(),
            &format!(r#"{{"error":{{"type":"usage_limit_reached","resets_at":{in_an_hour}}}}}"#),
        );
        let wait = err.retry_after.expect("reset time").as_secs();
        assert!((3590..=3600).contains(&wait), "got {wait}s");

        for name in QUOTA_ERRORS {
            let err = ProviderError::from_status(
                "OpenAI",
                StatusCode::TOO_MANY_REQUESTS,
                &HeaderMap::new(),
                &format!(r#"{{"error":{{"code":"{name}","message":"spent"}}}}"#),
            );
            assert_eq!(err.kind, ProviderErrorKind::Fatal, "{name}");
        }
    }

    #[test]
    fn ordinary_rate_limit_stays_transient() {
        let err = ProviderError::from_status(
            "OpenAI",
            StatusCode::TOO_MANY_REQUESTS,
            &HeaderMap::new(),
            r#"{"error":{"type":"rate_limit_error","code":"rate_limit_exceeded","message":"slow down"}}"#,
        );
        assert_eq!(err.kind, ProviderErrorKind::RateLimited);
        assert_eq!(err.retry_after, None);
        // The usage-limit names only matter on a 429.
        let err = ProviderError::from_status(
            "OpenAI",
            StatusCode::BAD_REQUEST,
            &HeaderMap::new(),
            r#"{"error":{"type":"usage_limit_reached"}}"#,
        );
        assert!(
            err.message.starts_with("OpenAI returned HTTP 400"),
            "got {}",
            err.message
        );
    }

    #[test]
    fn stream_error_codes_map_to_kinds() {
        let kind = |code: &str| ProviderError::from_stream_error(Some(code), String::new()).kind;
        assert_eq!(kind("overloaded_error"), ProviderErrorKind::Overloaded);
        assert_eq!(kind("rate_limit_error"), ProviderErrorKind::RateLimited);
        assert_eq!(kind("rate_limit_exceeded"), ProviderErrorKind::RateLimited);
        assert_eq!(kind("slow_down"), ProviderErrorKind::RateLimited);
        assert_eq!(kind("server_is_overloaded"), ProviderErrorKind::Overloaded);
        assert_eq!(kind("insufficient_quota"), ProviderErrorKind::Fatal);
        assert_eq!(kind("api_error"), ProviderErrorKind::Server);
        assert_eq!(kind("server_error"), ProviderErrorKind::Server);
        assert_eq!(kind("invalid_request_error"), ProviderErrorKind::Fatal);
        assert_eq!(kind("context_length_exceeded"), ProviderErrorKind::Fatal);
        assert_eq!(kind("authentication_error"), ProviderErrorKind::Auth);
        assert_eq!(kind("invalid_api_key"), ProviderErrorKind::Auth);
        assert_eq!(kind("permission_error"), ProviderErrorKind::Auth);
        assert_eq!(
            ProviderError::from_stream_error(None, String::new()).kind,
            ProviderErrorKind::Fatal
        );
    }

    #[test]
    fn context_overflow_is_recognised_in_each_provider_wording() {
        let headers = HeaderMap::new();
        let anthropic = ProviderError::from_status(
            "anthropic",
            StatusCode::BAD_REQUEST,
            &headers,
            r#"{"type":"error","error":{"type":"invalid_request_error","message":"prompt is too long: 210000 tokens > 200000 maximum"}}"#,
        );
        assert!(anthropic.is_context_overflow(), "{}", anthropic.message);

        let openai = ProviderError::from_status(
            "openai",
            StatusCode::BAD_REQUEST,
            &headers,
            r#"{"error":{"message":"This model's maximum context length is 128000 tokens.","code":"context_length_exceeded"}}"#,
        );
        assert!(openai.is_context_overflow(), "{}", openai.message);

        let responses = ProviderError::from_stream_error(
            Some("context_length_exceeded"),
            "Your input exceeds the context window of this model.".to_string(),
        );
        assert!(responses.is_context_overflow());

        // Wrapped errors are found too.
        let wrapped = anyhow::Error::from(responses).context("turn failed");
        assert!(is_context_overflow(&wrapped));
    }

    #[test]
    fn context_overflow_is_recognised_without_wording() {
        let headers = HeaderMap::new();
        // The 413 body names the cause only in `error.type`, which the
        // message leaves out.
        let too_large = ProviderError::from_status(
            "anthropic",
            StatusCode::PAYLOAD_TOO_LARGE,
            &headers,
            r#"{"type":"error","error":{"type":"request_too_large","message":"Request exceeds the maximum allowed number of bytes."}}"#,
        );
        assert!(!too_large.message.contains("request_too_large"));
        assert!(too_large.is_context_overflow(), "{}", too_large.message);

        // A gateway's 413 has no JSON body at all.
        let gateway = ProviderError::from_status(
            "anthropic",
            StatusCode::PAYLOAD_TOO_LARGE,
            &headers,
            "Request Entity Too Large",
        );
        assert!(gateway.is_context_overflow());

        // The same type inside a stream, and an unexplained message with
        // only the code to go by.
        let streamed = ProviderError::from_stream_error(
            Some("request_too_large"),
            "Anthropic API error: too big".to_string(),
        );
        assert!(streamed.is_context_overflow());
        let coded = ProviderError::from_status(
            "openai",
            StatusCode::BAD_REQUEST,
            &headers,
            r#"{"error":{"message":"Invalid request.","code":"context_length_exceeded"}}"#,
        );
        assert!(coded.is_context_overflow());

        // Prompt plus `max_tokens` over the window.
        let output_room = ProviderError::from_status(
            "anthropic",
            StatusCode::BAD_REQUEST,
            &headers,
            r#"{"type":"error","error":{"type":"invalid_request_error","message":"input length and `max_tokens` exceed context limit: 188240 + 20000 > 200000, decrease input length or `max_tokens` and try again"}}"#,
        );
        assert!(output_room.is_context_overflow());
    }

    #[test]
    fn other_failures_are_not_context_overflow() {
        let headers = HeaderMap::new();
        let auth = ProviderError::from_status(
            "anthropic",
            StatusCode::UNAUTHORIZED,
            &headers,
            r#"{"error":{"message":"invalid x-api-key"}}"#,
        );
        assert!(!auth.is_context_overflow());
        // A per-minute token limit is a rate limit, not an overflow.
        let tpm = ProviderError::from_status(
            "openai",
            StatusCode::TOO_MANY_REQUESTS,
            &headers,
            r#"{"error":{"message":"Request too large: maximum context length tokens per min"}}"#,
        );
        assert!(!tpm.is_context_overflow());
        assert!(!is_context_overflow(&anyhow::anyhow!("prompt is too long")));
    }
}
