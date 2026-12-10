//! The `fake` provider kind: canned replies and scheduled failures, with no
//! network, to reproduce what a flaky or throttled endpoint does to a
//! session by hand and in tests.
//!
//! An entry names it with `kind = "fake"` and sets its behavior in
//! `options`:
//!
//! ```lua
//! rb.providers.setup({
//!   flaky = {
//!     kind = "fake",
//!     default_model = "fake",
//!     options = { schedule = { 429, 429, 429, "ok" }, cycle = true, retry_after = 2 },
//!   },
//! })
//! ```
//!
//! Each request the driver gets takes the next step of `schedule`: `"ok"`
//! answers with `reply`, an HTTP status (400 to 599) fails the way a real
//! endpoint's response with that status does, and `"reset"` fails as a
//! dropped connection. Past the end of the list every request succeeds, or
//! with `cycle = true` the list starts over. Every attempt counts, the
//! retries [`crate::RetryingProvider`] sends included, so `{ 429, 429, "ok" }`
//! cycled makes every turn wait through two retries.

use crate::config::ProviderConfig;
use crate::error::{ProviderError, ProviderErrorKind};
use crate::{
    ChannelStream, ModelList, ModelListing, Provider, ProviderEvent, ProviderEventStream,
    ProviderRequest, StopReason,
};
use anyhow::Result;
use async_trait::async_trait;
use rb_schema::usage::Usage;
use reqwest::StatusCode;
use reqwest::header::{HeaderMap, HeaderValue, RETRY_AFTER};
use serde_json::Value;
use std::sync::atomic::{AtomicUsize, Ordering};

/// The kind key entries name.
pub const KIND: &str = "fake";

const DEFAULT_REPLY: &str = "This is the fake provider's reply.";

/// What one request does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    /// Answer with the reply.
    Ok,
    /// Fail with an HTTP response of this status.
    Status(u16),
    /// Fail as a connection the peer reset.
    Reset,
}

/// The parsed `options` of a fake entry.
#[derive(Clone, Debug, PartialEq)]
pub struct FakeOptions {
    pub reply: String,
    pub schedule: Vec<Step>,
    pub cycle: bool,
    /// Seconds a failing response asks the client to wait, as `retry-after`.
    pub retry_after: Option<f64>,
}

impl Default for FakeOptions {
    fn default() -> Self {
        Self {
            reply: DEFAULT_REPLY.to_string(),
            schedule: Vec::new(),
            cycle: false,
            retry_after: None,
        }
    }
}

impl FakeOptions {
    /// Read an entry's `options`. An unknown key or a bad value is an error,
    /// so a typo never turns a failing schedule into a quiet one.
    pub fn parse(options: &Value) -> Result<Self, String> {
        let mut out = Self::default();
        let map = match options {
            Value::Null => return Ok(out),
            Value::Object(map) => map,
            other => return Err(format!("options must be a table, got {other}")),
        };
        for (key, value) in map {
            match key.as_str() {
                "reply" => {
                    out.reply = value
                        .as_str()
                        .ok_or("options.reply must be a string")?
                        .to_string();
                }
                "schedule" => {
                    let steps = value.as_array().ok_or("options.schedule must be a list")?;
                    out.schedule = steps.iter().map(parse_step).collect::<Result<_, _>>()?;
                }
                "cycle" => {
                    out.cycle = value.as_bool().ok_or("options.cycle must be a boolean")?;
                }
                "retry_after" => {
                    let secs = value
                        .as_f64()
                        .filter(|secs| *secs >= 0.0)
                        .ok_or("options.retry_after must be a number of seconds, 0 or more")?;
                    out.retry_after = Some(secs);
                }
                other => {
                    return Err(format!(
                        "options.{other}: unknown key (known: reply, schedule, cycle, retry_after)"
                    ));
                }
            }
        }
        Ok(out)
    }

    /// The step of request number `n`, counting from 0.
    pub fn step(&self, n: usize) -> Step {
        let len = self.schedule.len();
        match len {
            0 => Step::Ok,
            _ if self.cycle => self.schedule[n % len],
            _ => self.schedule.get(n).copied().unwrap_or(Step::Ok),
        }
    }
}

fn parse_step(value: &Value) -> Result<Step, String> {
    let bad = || {
        format!(
            "options.schedule: {value} is not a step (use \"ok\", \"reset\" or an HTTP status \
             from 400 to 599)"
        )
    };
    let status = match value {
        Value::String(word) if word == "ok" => return Ok(Step::Ok),
        Value::String(word) if word == "reset" => return Ok(Step::Reset),
        Value::String(word) => word.parse::<u16>().map_err(|_| bad())?,
        Value::Number(n) => n
            .as_u64()
            .and_then(|n| u16::try_from(n).ok())
            .ok_or_else(bad)?,
        _ => return Err(bad()),
    };
    if (400..=599).contains(&status) {
        Ok(Step::Status(status))
    } else {
        Err(bad())
    }
}

/// The driver: no network, a counter of the requests it got.
pub struct FakeProvider {
    name: String,
    model: String,
    options: FakeOptions,
    sent: AtomicUsize,
}

impl FakeProvider {
    pub fn new(spec: &ProviderConfig) -> Result<Self, ProviderError> {
        let options = FakeOptions::parse(&spec.options).map_err(|message| {
            ProviderError::new(
                ProviderErrorKind::Fatal,
                format!("provider '{}': {message}", spec.name),
            )
        })?;
        Ok(Self {
            name: spec.name.clone(),
            model: spec.default_model.clone(),
            options,
            sent: AtomicUsize::new(0),
        })
    }

    /// The error a failing step answers with, built the way a driver
    /// classifies a real response.
    fn failure(&self, step: Step) -> ProviderError {
        match step {
            Step::Reset => ProviderError::new(
                ProviderErrorKind::Connection,
                format!("{} connection failed: connection reset by peer", self.name),
            ),
            Step::Status(code) => {
                let mut headers = HeaderMap::new();
                if let Some(secs) = self.options.retry_after
                    && let Ok(value) = HeaderValue::from_str(&secs.to_string())
                {
                    headers.insert(RETRY_AFTER, value);
                }
                let status = StatusCode::from_u16(code).unwrap_or(StatusCode::BAD_GATEWAY);
                let body = serde_json::json!({
                    "error": { "message": format!("fake failure {code} (scheduled)") }
                });
                ProviderError::from_status(&self.name, status, &headers, &body.to_string())
            }
            Step::Ok => unreachable!("a successful step is no failure"),
        }
    }
}

#[async_trait]
impl Provider for FakeProvider {
    async fn send(&self, _request: ProviderRequest) -> Result<ProviderEventStream> {
        let n = self.sent.fetch_add(1, Ordering::Relaxed);
        let step = self.options.step(n);
        if step != Step::Ok {
            return Err(self.failure(step).into());
        }
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let _ = tx.send(Ok(ProviderEvent::MessageStart));
        let mut words = 0u32;
        for word in self.options.reply.split_inclusive(' ') {
            words += 1;
            let _ = tx.send(Ok(ProviderEvent::TextDelta {
                text: word.to_string(),
            }));
        }
        let _ = tx.send(Ok(ProviderEvent::MessageStop {
            stop_reason: StopReason::EndTurn,
            usage: Some(Usage {
                output_tokens: words,
                ..Usage::default()
            }),
        }));
        Ok(Box::pin(ChannelStream::new(rx)))
    }

    async fn list_models(&self) -> ModelListing {
        ModelListing::Listed(ModelList {
            slugs: vec![self.model.clone()],
            context_windows: Default::default(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::retry::{RetryPolicy, RetryingProvider};
    use futures_util::StreamExt;
    use rb_schema::event::RetryCause;
    use rb_schema::model::ReasoningEffort;
    use serde_json::json;
    use std::sync::Arc;
    use std::time::Duration;

    fn request() -> ProviderRequest {
        ProviderRequest {
            model: "fake".to_string(),
            reasoning_effort: ReasoningEffort::Off,
            ..Default::default()
        }
    }

    fn spec(options: Value) -> ProviderConfig {
        let mut spec = crate::config::builtin_catalog()
            .into_iter()
            .next()
            .expect("a catalog entry");
        spec.name = "flaky".to_string();
        spec.kind = crate::config::ProviderKind::parse(KIND).unwrap();
        spec.default_model = "fake".to_string();
        spec.options = options;
        spec
    }

    #[test]
    fn a_schedule_says_what_each_request_does() {
        use Step::*;
        let cases: &[(Value, &[Step])] = &[
            // No schedule: every request answers.
            (json!(null), &[Ok, Ok, Ok]),
            // Every request fails.
            (
                json!({ "schedule": [429], "cycle": true }),
                &[Status(429); 4],
            ),
            // The first two fail, then every one answers.
            (
                json!({ "schedule": ["429", 503] }),
                &[Status(429), Status(503), Ok, Ok],
            ),
            // Every third fails.
            (
                json!({ "schedule": ["ok", "ok", "reset"], "cycle": true }),
                &[Ok, Ok, Reset, Ok, Ok, Reset],
            ),
        ];
        for (options, want) in cases {
            let parsed = FakeOptions::parse(options).expect("parses");
            let got: Vec<Step> = (0..want.len()).map(|n| parsed.step(n)).collect();
            assert_eq!(&got, want, "{options}");
        }
    }

    #[test]
    fn bad_options_are_errors_that_name_the_key() {
        let cases = [
            (json!({ "shedule": [429] }), "options.shedule: unknown key"),
            (json!({ "schedule": [200] }), "200 is not a step"),
            (json!({ "schedule": ["later"] }), "\"later\" is not a step"),
            (
                json!({ "schedule": 429 }),
                "options.schedule must be a list",
            ),
            (json!({ "retry_after": -1 }), "options.retry_after"),
            (json!("x"), "options must be a table"),
        ];
        for (options, want) in cases {
            let error = FakeOptions::parse(&options).expect_err("refused");
            assert!(error.contains(want), "{options}: {error}");
        }
    }

    /// A scheduled 429 goes through the real retry layer: it is classified
    /// as a rate limit, its `retry-after` sets the wait, and the request
    /// that gets through answers with the reply.
    #[tokio::test(start_paused = true)]
    async fn scheduled_rate_limits_are_retried_and_then_answered() {
        let fake = FakeProvider::new(&spec(json!({
            "reply": "all good",
            "schedule": [429, 429],
            "retry_after": 2,
        })))
        .expect("builds");
        let retrying = RetryingProvider::new(Arc::new(fake), RetryPolicy::new(5));
        let mut stream = retrying.send(request()).await.expect("stream");
        let mut retries = Vec::new();
        let mut text = String::new();
        while let Some(event) = stream.next().await {
            match event.expect("the retries hide the 429s") {
                ProviderEvent::Retry {
                    attempt,
                    max_retries,
                    delay,
                    cause,
                    status,
                    reason,
                } => {
                    assert!(reason.contains("HTTP 429"), "{reason}");
                    retries.push((attempt, max_retries, delay, cause, status));
                }
                ProviderEvent::TextDelta { text: delta } => text.push_str(&delta),
                _ => {}
            }
        }
        let wait = Duration::from_secs(2);
        let limited = (RetryCause::RateLimited, Some(429));
        assert_eq!(
            retries,
            vec![
                (1, 5, wait, limited.0, limited.1),
                (2, 5, wait, limited.0, limited.1),
            ]
        );
        assert_eq!(text, "all good");
    }

    /// A reset carries no status; retries run out into the final error.
    #[tokio::test(start_paused = true)]
    async fn a_schedule_that_never_answers_ends_in_the_error() {
        let fake = FakeProvider::new(&spec(json!({ "schedule": ["reset"], "cycle": true })))
            .expect("builds");
        let retrying = RetryingProvider::new(Arc::new(fake), RetryPolicy::new(2));
        let mut stream = retrying.send(request()).await.expect("stream");
        let mut causes = Vec::new();
        let mut error = None;
        while let Some(event) = stream.next().await {
            match event {
                Ok(ProviderEvent::Retry { cause, status, .. }) => causes.push((cause, status)),
                Ok(_) => {}
                Err(e) => error = Some(e.to_string()),
            }
        }
        assert_eq!(causes, vec![(RetryCause::Connection, None); 2]);
        let error = error.expect("the last failure is reported");
        assert!(error.contains("connection reset"), "{error}");
        assert!(error.contains("gave up after 2 retries"), "{error}");
    }

    #[test]
    fn bad_options_refuse_the_build() {
        let Err(error) = FakeProvider::new(&spec(json!({ "cycle": "yes" }))) else {
            panic!("built");
        };
        assert_eq!(error.kind, ProviderErrorKind::Fatal);
        assert!(
            error.message.contains("provider 'flaky'"),
            "{}",
            error.message
        );
    }
}
