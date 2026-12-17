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
//!
//! A host can script the fake instead ([`Script`], [`scripted_kinds`]):
//! every model turn then takes what the host queued, piece by piece, and
//! waits for more when nothing is queued, so a host drives a real session
//! one step at a time. A request for the reviewer's model takes the next
//! queued verdict.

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
use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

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

// ---------------------------------------------------------------------------
// The scripted fake
// ---------------------------------------------------------------------------

/// What a host queues for the model's turns.
#[derive(Clone, Debug, PartialEq)]
pub enum Piece {
    /// Reasoning text, in deltas `pause` apart (all at once when zero).
    Thinking { text: String, pause: Duration },
    /// Reply text, in deltas `pause` apart.
    Text { text: String, pause: Duration },
    /// A call: the response ends with it, and the next request (with the
    /// call's result) takes what comes after it.
    Tool {
        id: String,
        name: String,
        input: Value,
    },
    /// The response ends here: the turn is over.
    End,
    /// The next request fails: with an HTTP response of this status, or
    /// (`None`) as a reset connection. `retry_after` is the response's
    /// `retry-after`, in seconds.
    Fail {
        status: Option<u16>,
        retry_after: Option<f64>,
    },
}

/// A verdict the reviewer's next request answers with.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Verdict {
    /// `allow`, `deny` or `defer`.
    pub decision: String,
    pub reason: String,
}

/// The reviewer's next answer: a verdict, or a failed request.
enum Review {
    Verdict(Verdict),
    Fail {
        status: Option<u16>,
        retry_after: Option<f64>,
    },
}

struct Queues {
    pieces: VecDeque<Piece>,
    verdicts: VecDeque<Review>,
    /// Model requests that wait on an empty queue. Each counts itself
    /// while it waits and uncounts itself when it gets a piece or is
    /// dropped (its turn was cancelled).
    waiters: usize,
    /// Every event a scripted stream sent was read: the engine has asked
    /// for more than there is.
    drained: bool,
    /// The last scripted request failed before any content, and none came
    /// after it: the engine waits out a retry, or the turn failed.
    failed: bool,
    /// Requests the scripted fake took, for the host to tell work was done.
    taken: usize,
}

impl Default for Queues {
    fn default() -> Self {
        Self {
            pieces: VecDeque::new(),
            verdicts: VecDeque::new(),
            waiters: 0,
            drained: true,
            failed: false,
            taken: 0,
        }
    }
}

/// The queue a host fills and the scripted fake drains.
#[derive(Default)]
pub struct Script {
    queues: Mutex<Queues>,
    wake: tokio::sync::Notify,
}

impl Script {
    fn lock(&self) -> std::sync::MutexGuard<'_, Queues> {
        self.queues.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Queue `pieces` for the model's turns.
    pub fn push(&self, pieces: impl IntoIterator<Item = Piece>) {
        let mut queues = self.lock();
        queues.pieces.extend(pieces);
        // What was scripted before is spent: a failure's wait is not this.
        queues.failed = false;
        drop(queues);
        self.wake.notify_waiters();
    }

    /// Forget that the last request failed: a new turn starts.
    pub fn forget_failure(&self) {
        self.lock().failed = false;
    }

    /// Whether the model can go no further until the host scripts more: a
    /// request waits on an empty queue and the engine read every event
    /// the fake sent.
    pub fn starved(&self) -> bool {
        let queues = self.lock();
        queues.waiters > 0 && queues.drained && queues.pieces.is_empty()
    }

    /// Whether the last request failed before any content and no request
    /// came since: the engine waits out a retry, or gave up.
    pub fn failed(&self) -> bool {
        self.lock().failed
    }

    /// Queue the reviewer's next verdict.
    pub fn verdict(&self, verdict: Verdict) {
        self.lock().verdicts.push_back(Review::Verdict(verdict));
    }

    /// Fail the reviewer's next request, as `status` would (`None`: the
    /// connection resets), with the `retry-after` the response gives.
    pub fn review_failure(&self, status: Option<u16>, retry_after: Option<f64>) {
        self.lock().verdicts.push_back(Review::Fail {
            status,
            retry_after,
        });
    }

    /// Whether a model request waits for something to be queued: the turn
    /// can go no further on its own.
    pub fn waiting(&self) -> bool {
        self.lock().waiters > 0
    }

    /// Pieces queued and not taken yet.
    pub fn pending(&self) -> usize {
        self.lock().pieces.len()
    }

    /// Model requests taken so far.
    pub fn taken(&self) -> usize {
        self.lock().taken
    }

    /// The next piece, waiting for one. Dropping the future while it
    /// waits takes nothing.
    async fn next(&self) -> Piece {
        let mut counted: Option<Waiter<'_>> = None;
        loop {
            // Registered before the queue is looked at: a push between the
            // look and the wait still wakes it.
            let notified = self.wake.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let mut queues = self.lock();
                if let Some(piece) = queues.pieces.pop_front() {
                    drop(queues);
                    drop(counted);
                    return piece;
                }
                if counted.is_none() {
                    queues.waiters += 1;
                    counted = Some(Waiter(self));
                }
            }
            notified.await;
        }
    }
}

/// A scripted response's stream, which tells the script when the engine
/// has read every event sent so far.
struct Watched {
    inner: ChannelStream<Result<ProviderEvent>>,
    script: Arc<Script>,
}

impl futures_util::Stream for Watched {
    type Item = Result<ProviderEvent>;

    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        let polled = std::pin::Pin::new(&mut self.inner).poll_next(cx);
        self.script.lock().drained = !matches!(polled, std::task::Poll::Ready(Some(_)));
        polled
    }
}

impl Drop for Watched {
    fn drop(&mut self) {
        self.script.lock().drained = true;
    }
}

/// One waiting request, counted in [`Queues::waiters`] while it lives.
struct Waiter<'a>(&'a Script);

impl Drop for Waiter<'_> {
    fn drop(&mut self) {
        self.0.lock().waiters -= 1;
    }
}

/// The models of a scripted entry: the turns', the reviewer's (verdicts)
/// and any other (titles, summaries), which gets a short canned reply.
pub const SCRIPTED_MODEL: &str = "fake";
pub const REVIEW_MODEL: &str = "fake-review";

/// The built-in kinds with `fake` scripted by `script`.
pub fn scripted_kinds(script: Arc<Script>) -> crate::ProviderKinds {
    let mut kinds = crate::ProviderKinds::builtin();
    kinds
        .register_in(
            Arc::new(ScriptedFactory { script }),
            rb_schema::registry::Origin::new(rb_schema::registry::Layer::Builtin),
            rb_schema::registry::Replace::Yes,
        )
        .expect("the fake kind takes the scripted factory");
    kinds
}

struct ScriptedFactory {
    script: Arc<Script>,
}

impl crate::kinds::ProviderFactory for ScriptedFactory {
    fn kind(&self) -> &str {
        KIND
    }

    fn build(
        &self,
        spec: &ProviderConfig,
        _creds: Arc<dyn crate::credential::CredentialSource>,
        _http: &crate::kinds::HttpOptions,
    ) -> Result<Arc<dyn Provider>, ProviderError> {
        Ok(Arc::new(ScriptedProvider {
            name: spec.name.clone(),
            script: self.script.clone(),
        }))
    }
}

/// The fake a host scripts.
struct ScriptedProvider {
    name: String,
    script: Arc<Script>,
}

impl ScriptedProvider {
    fn failure(&self, status: Option<u16>, retry_after: Option<f64>) -> ProviderError {
        FakeProvider {
            name: self.name.clone(),
            model: SCRIPTED_MODEL.to_string(),
            options: FakeOptions {
                retry_after,
                ..FakeOptions::default()
            },
            sent: AtomicUsize::new(0),
        }
        .failure(status.map_or(Step::Reset, Step::Status))
    }
}

type Sender = tokio::sync::mpsc::UnboundedSender<Result<ProviderEvent>>;

/// `text` in deltas of a few words, `pause` apart.
async fn deltas(tx: &Sender, text: &str, pause: Duration, make: fn(String) -> ProviderEvent) {
    if pause.is_zero() {
        let _ = tx.send(Ok(make(text.to_string())));
        return;
    }
    let words: Vec<&str> = text.split_inclusive(char::is_whitespace).collect();
    for (n, chunk) in words.chunks(3).enumerate() {
        if n > 0 {
            tokio::time::sleep(pause).await;
        }
        let _ = tx.send(Ok(make(chunk.concat())));
    }
}

fn stop(tx: &Sender, stop_reason: StopReason) {
    let _ = tx.send(Ok(ProviderEvent::MessageStop {
        stop_reason,
        usage: Some(Usage {
            input_tokens: 1200,
            output_tokens: 80,
            ..Usage::default()
        }),
    }));
}

#[async_trait]
impl Provider for ScriptedProvider {
    async fn send(&self, request: ProviderRequest) -> Result<ProviderEventStream> {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        if request.model == REVIEW_MODEL {
            let next = self.script.lock().verdicts.pop_front();
            let verdict = match next {
                Some(Review::Verdict(verdict)) => verdict,
                Some(Review::Fail {
                    status,
                    retry_after,
                }) => return Err(self.failure(status, retry_after).into()),
                None => Verdict {
                    decision: "allow".into(),
                    reason: "Nothing scripted a verdict for this call.".into(),
                },
            };
            let _ = tx.send(Ok(ProviderEvent::MessageStart));
            let answer = serde_json::json!({
                "decision": verdict.decision,
                "reason": verdict.reason,
            });
            let _ = tx.send(Ok(ProviderEvent::TextDelta {
                text: answer.to_string(),
            }));
            stop(&tx, StopReason::EndTurn);
            return Ok(Box::pin(ChannelStream::new(rx)));
        }
        if request.model != SCRIPTED_MODEL {
            // A title or a summary: nothing a host scripts.
            let _ = tx.send(Ok(ProviderEvent::MessageStart));
            let _ = tx.send(Ok(ProviderEvent::TextDelta {
                text: "Harness session".into(),
            }));
            stop(&tx, StopReason::EndTurn);
            return Ok(Box::pin(ChannelStream::new(rx)));
        }
        {
            let mut queues = self.script.lock();
            queues.taken += 1;
            queues.failed = false;
        }
        // The request waits for the response's first piece, as a real one
        // waits for the endpoint: a failure then fails the request, before
        // any content, which the retry layer retries.
        let first = self.script.next().await;
        if let Piece::Fail {
            status,
            retry_after,
        } = first
        {
            self.script.lock().failed = true;
            return Err(self.failure(status, retry_after).into());
        }
        let script = self.script.clone();
        let name = self.name.clone();
        tokio::spawn(async move {
            let _ = tx.send(Ok(ProviderEvent::MessageStart));
            let mut thinking = String::new();
            let mut next = Some(first);
            loop {
                // A stream the engine dropped (the turn was stopped) takes
                // no more: what is queued is the next turn's.
                let piece = match next.take() {
                    Some(piece) => piece,
                    None => tokio::select! {
                        piece = script.next() => piece,
                        () = tx.closed() => return,
                    },
                };
                if matches!(piece, Piece::Text { .. } | Piece::Tool { .. } | Piece::End)
                    && !thinking.is_empty()
                {
                    let _ = tx.send(Ok(ProviderEvent::ThinkingDone {
                        text: std::mem::take(&mut thinking),
                        signature: None,
                        replay: None,
                    }));
                }
                match piece {
                    Piece::Thinking { text, pause } => {
                        thinking.push_str(&text);
                        deltas(&tx, &text, pause, |text| ProviderEvent::ThinkingDelta {
                            text,
                        })
                        .await;
                    }
                    Piece::Text { text, pause } => {
                        deltas(&tx, &text, pause, |text| ProviderEvent::TextDelta { text }).await;
                    }
                    Piece::Tool { id, name, input } => {
                        let _ = tx.send(Ok(ProviderEvent::ToolUseStart {
                            id: id.clone(),
                            name,
                        }));
                        let _ = tx.send(Ok(ProviderEvent::ToolUseDelta {
                            id: id.clone(),
                            partial_json: input.to_string(),
                        }));
                        let _ = tx.send(Ok(ProviderEvent::ToolUseStop { id }));
                        stop(&tx, StopReason::ToolUse);
                        return;
                    }
                    Piece::End => {
                        stop(&tx, StopReason::EndTurn);
                        return;
                    }
                    // After content has streamed, a failure breaks the
                    // stream, as a dropped connection does.
                    Piece::Fail { .. } => {
                        let _ = tx.send(Err(ProviderError::new(
                            ProviderErrorKind::Connection,
                            format!("{name} connection failed: the stream broke off"),
                        )
                        .into()));
                        return;
                    }
                }
            }
        });
        Ok(Box::pin(Watched {
            inner: ChannelStream::new(rx),
            script: self.script.clone(),
        }))
    }

    async fn list_models(&self) -> ModelListing {
        ModelListing::Listed(ModelList {
            slugs: vec![SCRIPTED_MODEL.to_string(), REVIEW_MODEL.to_string()],
            context_windows: Default::default(),
        })
    }

    fn response_format_support(&self, _model: &str) -> crate::ResponseFormatSupport {
        crate::ResponseFormatSupport::JsonOnly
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

    fn scripted() -> (Arc<Script>, Arc<dyn Provider>) {
        use crate::kinds::ProviderFactory as _;
        let script = Arc::new(Script::default());
        let provider = ScriptedFactory {
            script: script.clone(),
        }
        .build(
            &spec(json!(null)),
            Arc::new(crate::credential::NoCredential),
            &crate::kinds::HttpOptions::default(),
        )
        .expect("builds");
        (script, provider)
    }

    async fn events(stream: ProviderEventStream) -> Vec<String> {
        stream
            .map(|event| match event {
                Ok(ProviderEvent::TextDelta { text }) => format!("text {text}"),
                Ok(ProviderEvent::ThinkingDelta { text }) => format!("thinking {text}"),
                Ok(ProviderEvent::ThinkingDone { text, .. }) => format!("finished {text}"),
                Ok(ProviderEvent::ToolUseStart { name, .. }) => format!("tool {name}"),
                Ok(ProviderEvent::ToolUseDelta { partial_json, .. }) => {
                    format!("input {partial_json}")
                }
                Ok(ProviderEvent::MessageStop { stop_reason, .. }) => {
                    format!("stop {stop_reason:?}")
                }
                Ok(ProviderEvent::Retry { attempt, .. }) => format!("retry {attempt}"),
                Ok(other) => format!("{other:?}")
                    .split_whitespace()
                    .next()
                    .unwrap()
                    .to_string(),
                Err(error) => format!("error {error}"),
            })
            .collect()
            .await
    }

    /// A turn's requests take what the host queued, one response each: the
    /// thinking and the call end the first, the text and the end the next.
    #[tokio::test]
    async fn a_scripted_turn_answers_with_what_the_host_queued() {
        let (script, provider) = scripted();
        script.push([
            Piece::Thinking {
                text: "Read it first.".into(),
                pause: Duration::ZERO,
            },
            Piece::Tool {
                id: "t1".into(),
                name: "read_file".into(),
                input: json!({ "path": "a.rs" }),
            },
            Piece::Text {
                text: "Done.".into(),
                pause: Duration::ZERO,
            },
            Piece::End,
        ]);
        let first = events(provider.send(request()).await.unwrap()).await;
        assert_eq!(
            first,
            [
                "MessageStart",
                "thinking Read it first.",
                "finished Read it first.",
                "tool read_file",
                r#"input {"path":"a.rs"}"#,
                "ToolUseStop",
                "stop ToolUse",
            ]
        );
        let second = events(provider.send(request()).await.unwrap()).await;
        assert_eq!(second, ["MessageStart", "text Done.", "stop EndTurn"]);
        assert_eq!((script.pending(), script.taken()), (0, 2));
    }

    /// A request waits for its first piece, and says so: the host sees the
    /// model waiting, then queues what it says.
    #[tokio::test]
    async fn a_request_waits_for_the_host() {
        let (script, provider) = scripted();
        let (stream, ()) = tokio::join!(provider.send(request()), async {
            while !script.waiting() {
                tokio::task::yield_now().await;
            }
            script.push([
                Piece::Text {
                    text: "Here.".into(),
                    pause: Duration::ZERO,
                },
                Piece::End,
            ]);
        });
        let got = events(stream.unwrap()).await;
        assert_eq!(got, ["MessageStart", "text Here.", "stop EndTurn"]);
        assert!(!script.waiting());
    }

    /// Queued failures fail the requests that take them, as an endpoint's
    /// responses do, and the retry layer waits them out.
    #[tokio::test(start_paused = true)]
    async fn queued_failures_are_retried_through_the_retry_layer() {
        let (script, provider) = scripted();
        let fail = Piece::Fail {
            status: Some(429),
            retry_after: Some(3.0),
        };
        script.push([
            fail.clone(),
            fail,
            Piece::Text {
                text: "Through.".into(),
                pause: Duration::ZERO,
            },
            Piece::End,
        ]);
        let retrying = RetryingProvider::new(provider, RetryPolicy::new(5));
        let got = events(retrying.send(request()).await.unwrap()).await;
        assert_eq!(
            got,
            [
                "retry 1",
                "retry 2",
                "MessageStart",
                "text Through.",
                "stop EndTurn"
            ]
        );
    }

    /// The reviewer's model answers with the next verdict, as JSON; any
    /// other model (a title, a summary) with a canned line, the script
    /// untouched.
    #[tokio::test]
    async fn the_reviewer_takes_verdicts_and_other_models_take_nothing() {
        let (script, provider) = scripted();
        script.verdict(Verdict {
            decision: "defer".into(),
            reason: "it deletes files".into(),
        });
        let review = ProviderRequest {
            model: REVIEW_MODEL.into(),
            ..request()
        };
        let got = events(provider.send(review.clone()).await.unwrap()).await;
        assert_eq!(
            got[1],
            r#"text {"decision":"defer","reason":"it deletes files"}"#
        );
        // With none queued, the reviewer allows.
        let got = events(provider.send(review).await.unwrap()).await;
        assert!(got[1].contains(r#""decision":"allow""#), "{got:?}");
        let small = ProviderRequest {
            model: "fake-small".into(),
            ..request()
        };
        let got = events(provider.send(small).await.unwrap()).await;
        assert_eq!(got[1], "text Harness session");
        assert_eq!(script.taken(), 0);
    }

    /// A turn stopped while its response waits for more takes nothing
    /// queued after it: the next turn's request gets it, and the model
    /// counts as waiting only while a live request waits.
    #[tokio::test]
    async fn a_dropped_stream_leaves_the_queue_to_the_next_request() {
        let (script, provider) = scripted();
        script.push([Piece::Thinking {
            text: "Hmm.".into(),
            pause: Duration::ZERO,
        }]);
        let mut first = provider.send(request()).await.unwrap();
        assert!(matches!(
            first.next().await,
            Some(Ok(ProviderEvent::MessageStart))
        ));
        assert!(matches!(
            first.next().await,
            Some(Ok(ProviderEvent::ThinkingDelta { .. }))
        ));
        while !script.waiting() {
            tokio::task::yield_now().await;
        }
        drop(first);
        while script.waiting() {
            tokio::task::yield_now().await;
        }
        script.push([
            Piece::Text {
                text: "Fresh.".into(),
                pause: Duration::ZERO,
            },
            Piece::End,
        ]);
        let got = events(provider.send(request()).await.unwrap()).await;
        assert_eq!(got, ["MessageStart", "text Fresh.", "stop EndTurn"]);
    }

    /// A request dropped before its first piece stops waiting too.
    #[tokio::test]
    async fn a_request_dropped_before_its_first_piece_stops_waiting() {
        let (script, provider) = scripted();
        let pending = provider.send(request());
        let timed = tokio::time::timeout(Duration::ZERO, pending).await;
        assert!(timed.is_err(), "nothing is queued");
        assert!(!script.waiting());
        assert_eq!(script.pending(), 0);
    }
}
