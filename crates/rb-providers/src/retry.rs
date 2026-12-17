//! Retrying of transient provider failures.
//!
//! [`RetryingProvider`] wraps any [`Provider`]. A request that fails for a
//! transient reason before the model produced any content is sent again
//! after a backoff. Nothing was shown to the user and nothing was recorded,
//! so the retry is invisible apart from a notice. Once content has arrived a
//! retry would replay text the user already saw, so the failure is passed on
//! and the agent loop decides what to keep.

use crate::error::ProviderError;
use crate::{
    ChannelStream, Provider, ProviderEvent, ProviderEventStream, ProviderRequest, SubscriptionUsage,
};
use anyhow::Result;
use async_trait::async_trait;
use futures_util::StreamExt;
use rand::Rng;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;

/// When and how long to wait before sending a failed request again.
#[derive(Clone, Copy, Debug)]
pub struct RetryPolicy {
    /// Retries after the first attempt. Zero disables retrying.
    pub max_retries: u32,
    /// Wait before the first retry. It doubles on each further retry.
    pub base_delay: Duration,
    /// Ceiling for the doubling.
    pub max_delay: Duration,
    /// Longest provider-requested wait (`retry-after`) worth sitting
    /// through. A longer one is reported to the user instead: nobody wants
    /// a turn that silently sleeps for an hour.
    pub max_retry_after: Duration,
    /// Explicit configuration clamps the delay even for long Retry-After
    /// hints. None retains the separate default cutoff for such hints.
    pub delay_cap: Option<Duration>,
}

impl RetryPolicy {
    pub fn new(max_retries: u32) -> Self {
        Self {
            max_retries,
            base_delay: Duration::from_secs(1),
            max_delay: Duration::from_secs(30),
            max_retry_after: Duration::from_secs(60),
            delay_cap: None,
        }
    }

    /// The wait before retry number `retries_done + 1`, or `None` when the
    /// failure should be reported instead.
    fn delay_for(&self, error: &ProviderError, retries_done: u32) -> Option<Duration> {
        if !error.kind.is_transient() || retries_done >= self.max_retries {
            return None;
        }
        if let Some(cap) = self.delay_cap {
            if cap.is_zero() {
                return None;
            }
            let delay = error
                .retry_after
                .unwrap_or_default()
                .max(self.backoff(retries_done));
            return Some(delay.min(cap));
        }
        match error.retry_after {
            // A reset time is a lower bound. Repeated zero or tiny hints
            // must never short-circuit the client's exponential backoff.
            Some(wait) if wait <= self.max_retry_after => {
                Some(wait.max(self.backoff(retries_done)))
            }
            Some(_) => None,
            None => Some(self.backoff(retries_done)),
        }
    }

    /// Exponential backoff with jitter, so parallel agents that were
    /// throttled together do not all come back at the same instant.
    fn backoff(&self, retries_done: u32) -> Duration {
        let doubled = self
            .base_delay
            .saturating_mul(2u32.saturating_pow(retries_done));
        let capped = doubled.min(self.max_delay);
        capped.mul_f64(rand::thread_rng().gen_range(0.75..=1.0))
    }
}

/// A [`Provider`] that retries its inner provider's transient failures.
pub struct RetryingProvider {
    inner: Arc<dyn Provider>,
    policy: RetryPolicy,
}

impl RetryingProvider {
    pub fn new(inner: Arc<dyn Provider>, policy: RetryPolicy) -> Self {
        Self { inner, policy }
    }
}

#[async_trait]
impl Provider for RetryingProvider {
    /// Returns at once. The request, its retries, and its failures all
    /// arrive through the stream, so a caller that stops listening (a
    /// cancelled turn) also stops a connection attempt or a backoff wait.
    async fn send(&self, request: ProviderRequest) -> Result<ProviderEventStream> {
        let (tx, rx) = mpsc::unbounded_channel();
        let policy = RetryPolicy {
            max_retries: request
                .transport
                .max_retries
                .unwrap_or(self.policy.max_retries),
            delay_cap: request
                .transport
                .max_retry_delay_secs
                .map(Duration::from_secs)
                .or(self.policy.delay_cap),
            ..self.policy
        };
        tokio::spawn(drive(self.inner.clone(), request, policy, tx));
        Ok(Box::pin(ChannelStream::new(rx)))
    }

    async fn subscription_usage(&self) -> Result<Option<SubscriptionUsage>> {
        self.inner.subscription_usage().await
    }

    async fn list_models(&self) -> crate::ModelListing {
        self.inner.list_models().await
    }

    fn response_format_support(&self, model: &str) -> crate::ResponseFormatSupport {
        self.inner.response_format_support(model)
    }
}

type EventSender = mpsc::UnboundedSender<Result<ProviderEvent>>;

/// How one attempt ended.
enum Attempt {
    /// The response completed, or the consumer stopped listening.
    Finished,
    Failed {
        error: anyhow::Error,
        /// Whether model output had already been forwarded.
        content_seen: bool,
    },
}

async fn drive(
    inner: Arc<dyn Provider>,
    request: ProviderRequest,
    policy: RetryPolicy,
    tx: EventSender,
) {
    let mut retries_done = 0u32;
    loop {
        let (error, content_seen) = match attempt(inner.as_ref(), request.clone(), &tx).await {
            Attempt::Finished => return,
            Attempt::Failed {
                error,
                content_seen,
            } => (error, content_seen),
        };

        let retry = match error.downcast_ref::<ProviderError>() {
            Some(typed) if !content_seen => policy
                .delay_for(typed, retries_done)
                .zip(typed.kind.retry_cause())
                .map(|(delay, cause)| (delay, cause, typed.status)),
            _ => None,
        };
        let Some((delay, cause, status)) = retry else {
            let _ = tx.send(Err(final_error(error, retries_done, &policy)));
            return;
        };

        retries_done += 1;
        tracing::warn!(
            error = %error,
            retry = retries_done,
            max_retries = policy.max_retries,
            delay_ms = delay.as_millis() as u64,
            "transient provider failure before any content, retrying"
        );
        let notice = ProviderEvent::Retry {
            attempt: retries_done,
            max_retries: policy.max_retries,
            delay,
            reason: error.to_string(),
            cause,
            status,
        };
        if tx.send(Ok(notice)).is_err() {
            return;
        }
        tokio::select! {
            biased;
            () = tx.closed() => return,
            () = tokio::time::sleep(delay) => {}
        }
    }
}

/// Run one request and forward its events.
async fn attempt(inner: &dyn Provider, request: ProviderRequest, tx: &EventSender) -> Attempt {
    let mut stream = tokio::select! {
        biased;
        () = tx.closed() => return Attempt::Finished,
        sent = inner.send(request) => match sent {
            Ok(stream) => stream,
            Err(error) => return Attempt::Failed { error, content_seen: false },
        },
    };
    let mut content_seen = false;
    loop {
        let item = tokio::select! {
            biased;
            () = tx.closed() => return Attempt::Finished,
            item = stream.next() => item,
        };
        match item {
            None => return Attempt::Finished,
            Some(Ok(event)) => {
                content_seen |= event.is_content();
                let last = matches!(event, ProviderEvent::MessageStop { .. });
                if tx.send(Ok(event)).is_err() || last {
                    return Attempt::Finished;
                }
            }
            Some(Err(error)) => {
                return Attempt::Failed {
                    error,
                    content_seen,
                };
            }
        }
    }
}

/// The error to report once retrying is over. Says how hard the daemon
/// tried, and when the provider asked for a wait too long to sit through,
/// how long that wait is.
fn final_error(error: anyhow::Error, retries_done: u32, policy: &RetryPolicy) -> anyhow::Error {
    let Some(typed) = error.downcast_ref::<ProviderError>() else {
        return error;
    };
    let mut message = typed.message.trim_end_matches('.').to_string();
    if let Some(wait) = typed.retry_after
        && policy.delay_cap.is_none()
        && wait > policy.max_retry_after
    {
        message.push_str(&format!(
            ". The provider asked to wait {} before trying again",
            format_wait(wait)
        ));
    }
    if retries_done > 0 {
        let noun = if retries_done == 1 {
            "retry"
        } else {
            "retries"
        };
        message.push_str(&format!(" (gave up after {retries_done} {noun})"));
    }
    ProviderError {
        message,
        ..typed.clone()
    }
    .into()
}

/// Render a wait for people: `45s`, `12m`, `3h 5m`.
pub fn format_wait(wait: Duration) -> String {
    let secs = wait.as_secs_f64();
    if secs < 1.0 {
        return format!("{}ms", wait.as_millis());
    }
    let secs = secs.round() as u64;
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m", secs.div_ceil(60))
    } else {
        let (hours, minutes) = (secs / 3600, (secs % 3600) / 60);
        if minutes == 0 {
            format!("{hours}h")
        } else {
            format!("{hours}h {minutes}m")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ReasoningEffort;
    use crate::error::ProviderErrorKind;
    use crate::testing::{self, Item, Script, ScriptedProvider, text};
    use std::sync::atomic::{AtomicU32, Ordering};

    fn request() -> ProviderRequest {
        ProviderRequest {
            model: "m".to_string(),
            reasoning_effort: ReasoningEffort::Off,
            ..Default::default()
        }
    }

    /// Millisecond delays so the tests run fast in real time.
    fn fast_policy(max_retries: u32) -> RetryPolicy {
        RetryPolicy {
            max_retries,
            base_delay: Duration::from_millis(2),
            max_delay: Duration::from_millis(8),
            max_retry_after: Duration::from_millis(200),
            delay_cap: None,
        }
    }

    fn overloaded() -> ProviderError {
        ProviderError::new(
            ProviderErrorKind::Overloaded,
            "Test is overloaded (HTTP 529)",
        )
    }

    fn stop() -> Item {
        testing::stop(None)
    }

    fn good_reply() -> Script {
        Script::Stream(vec![Ok(ProviderEvent::MessageStart), text("hello"), stop()])
    }

    /// What the consumer saw, flattened for assertions.
    #[derive(Debug, Default)]
    struct Seen {
        text: String,
        retries: Vec<(u32, u32, Duration)>,
        stopped: bool,
        error: Option<anyhow::Error>,
    }

    async fn collect(provider: Arc<dyn Provider>, policy: RetryPolicy) -> Seen {
        let retrying = RetryingProvider::new(provider, policy);
        let mut stream = retrying
            .send(request())
            .await
            .expect("send returns a stream");
        let mut seen = Seen::default();
        while let Some(item) = stream.next().await {
            match item {
                Ok(ProviderEvent::TextDelta { text }) => seen.text.push_str(&text),
                Ok(ProviderEvent::Retry {
                    attempt,
                    max_retries,
                    delay,
                    ..
                }) => seen.retries.push((attempt, max_retries, delay)),
                Ok(ProviderEvent::MessageStop { .. }) => seen.stopped = true,
                Ok(_) => {}
                Err(error) => {
                    seen.error = Some(error);
                    break;
                }
            }
        }
        seen
    }

    #[tokio::test]
    async fn successful_request_passes_through_untouched() {
        let provider = ScriptedProvider::new(vec![good_reply()]);
        let seen = collect(provider.clone(), fast_policy(3)).await;
        assert_eq!(seen.text, "hello");
        assert!(seen.stopped);
        assert!(seen.retries.is_empty());
        assert!(seen.error.is_none());
        assert_eq!(provider.calls(), 1);
    }

    #[tokio::test]
    async fn transient_send_failure_is_retried_until_it_succeeds() {
        let provider = ScriptedProvider::new(vec![
            Script::SendFails(overloaded()),
            Script::SendFails(overloaded()),
            good_reply(),
        ]);
        let seen = collect(provider.clone(), fast_policy(3)).await;
        assert_eq!(seen.text, "hello");
        assert!(seen.error.is_none());
        assert_eq!(provider.calls(), 3);
        // One notice per retry, numbered from 1.
        assert_eq!(
            seen.retries.iter().map(|r| (r.0, r.1)).collect::<Vec<_>>(),
            vec![(1, 3), (2, 3)]
        );
    }

    #[tokio::test]
    async fn failure_inside_the_stream_before_content_is_retried() {
        // A 200 followed by an in-stream overloaded error, or a connection
        // that resets before the first delta.
        let provider = ScriptedProvider::new(vec![
            Script::Stream(vec![Ok(ProviderEvent::MessageStart), Err(overloaded())]),
            good_reply(),
        ]);
        let seen = collect(provider.clone(), fast_policy(3)).await;
        assert_eq!(seen.text, "hello");
        assert!(seen.error.is_none());
        assert_eq!(provider.calls(), 2);
        assert_eq!(seen.retries.len(), 1);
    }

    #[tokio::test]
    async fn failure_after_content_is_not_retried() {
        let provider = ScriptedProvider::new(vec![
            Script::Stream(vec![
                Ok(ProviderEvent::MessageStart),
                text("partial"),
                Err(ProviderError::new(
                    ProviderErrorKind::Connection,
                    "connection to Test failed: reset",
                )),
            ]),
            good_reply(),
        ]);
        let seen = collect(provider.clone(), fast_policy(3)).await;
        // The partial text reached the consumer once and was not replayed.
        assert_eq!(seen.text, "partial");
        assert_eq!(provider.calls(), 1, "a second attempt would repeat output");
        assert!(seen.retries.is_empty());
        let error = seen.error.expect("the failure is passed on");
        assert_eq!(error.to_string(), "connection to Test failed: reset");
    }

    #[tokio::test]
    async fn fatal_failure_is_not_retried() {
        let provider = ScriptedProvider::new(vec![
            Script::SendFails(ProviderError::new(
                ProviderErrorKind::Fatal,
                "Test returned HTTP 400: bad request",
            )),
            good_reply(),
        ]);
        let seen = collect(provider.clone(), fast_policy(3)).await;
        assert_eq!(provider.calls(), 1);
        assert_eq!(
            seen.error.expect("fatal error surfaces").to_string(),
            "Test returned HTTP 400: bad request"
        );
    }

    #[tokio::test]
    async fn untyped_errors_are_not_retried() {
        struct Untyped(AtomicU32);
        #[async_trait]
        impl Provider for Untyped {
            async fn send(&self, _: ProviderRequest) -> Result<ProviderEventStream> {
                self.0.fetch_add(1, Ordering::SeqCst);
                Err(anyhow::anyhow!("not logged in"))
            }
        }
        let provider = Arc::new(Untyped(AtomicU32::new(0)));
        let seen = collect(provider.clone(), fast_policy(3)).await;
        assert_eq!(provider.0.load(Ordering::SeqCst), 1);
        assert_eq!(
            seen.error.expect("error surfaces").to_string(),
            "not logged in"
        );
    }

    #[tokio::test]
    async fn idle_timeout_is_reported_not_retried() {
        let provider = ScriptedProvider::new(vec![
            Script::SendFails(ProviderError::idle_timeout(
                "Test",
                Duration::from_secs(300),
            )),
            good_reply(),
        ]);
        let seen = collect(provider.clone(), fast_policy(3)).await;
        assert_eq!(provider.calls(), 1);
        let error = seen.error.expect("timeout surfaces");
        assert!(error.to_string().contains("no data from Test for 300s"));
    }

    #[tokio::test]
    async fn gives_up_after_max_retries_and_says_so() {
        let provider = ScriptedProvider::new(vec![Script::SendFails(overloaded())]);
        let seen = collect(provider.clone(), fast_policy(2)).await;
        assert_eq!(provider.calls(), 3, "first attempt plus two retries");
        assert_eq!(seen.retries.len(), 2);
        let error = seen.error.expect("exhausted retries surface the error");
        assert_eq!(
            error.to_string(),
            "Test is overloaded (HTTP 529) (gave up after 2 retries)"
        );
        // Still typed, so callers can tell what kind of failure it was.
        assert_eq!(
            error.downcast_ref::<ProviderError>().unwrap().kind,
            ProviderErrorKind::Overloaded
        );
    }

    #[tokio::test]
    async fn a_request_that_states_max_retries_overrides_the_policys() {
        let provider = ScriptedProvider::new(vec![Script::SendFails(overloaded())]);
        let retrying = RetryingProvider::new(provider.clone(), fast_policy(1));
        let mut asking = request();
        asking.transport.max_retries = Some(4);
        let mut stream = retrying.send(asking).await.unwrap();
        while stream.next().await.is_some() {}
        assert_eq!(provider.calls(), 5, "first attempt plus the request's four");

        // A request that states none keeps the driver's, which is global.
        let provider = ScriptedProvider::new(vec![Script::SendFails(overloaded())]);
        let retrying = RetryingProvider::new(provider.clone(), fast_policy(1));
        let mut stream = retrying.send(request()).await.unwrap();
        while stream.next().await.is_some() {}
        assert_eq!(provider.calls(), 2);

        // Zero from the request turns retrying off whatever the driver has.
        let provider = ScriptedProvider::new(vec![Script::SendFails(overloaded())]);
        let retrying = RetryingProvider::new(provider.clone(), fast_policy(3));
        let mut asking = request();
        asking.transport.max_retries = Some(0);
        let mut stream = retrying.send(asking).await.unwrap();
        while stream.next().await.is_some() {}
        assert_eq!(provider.calls(), 1);
    }

    #[tokio::test]
    async fn zero_max_retries_disables_retrying() {
        let provider = ScriptedProvider::new(vec![Script::SendFails(overloaded()), good_reply()]);
        let seen = collect(provider.clone(), fast_policy(0)).await;
        assert_eq!(provider.calls(), 1);
        assert_eq!(
            seen.error.expect("error surfaces").to_string(),
            "Test is overloaded (HTTP 529)"
        );
    }

    #[tokio::test]
    async fn retry_after_sets_the_wait() {
        let mut limited = ProviderError::new(ProviderErrorKind::RateLimited, "rate limited");
        limited.retry_after = Some(Duration::from_millis(60));
        let provider = ScriptedProvider::new(vec![Script::SendFails(limited), good_reply()]);

        let started = std::time::Instant::now();
        let seen = collect(provider.clone(), fast_policy(3)).await;
        assert_eq!(seen.text, "hello");
        // The notice carries the provider's wait exactly, not the 2ms
        // backoff, and the retry really waited that long.
        assert_eq!(seen.retries, vec![(1, 3, Duration::from_millis(60))]);
        assert!(started.elapsed() >= Duration::from_millis(60));
    }

    #[tokio::test]
    async fn overlong_retry_after_is_reported_instead_of_slept() {
        let mut limited =
            ProviderError::new(ProviderErrorKind::RateLimited, "Usage limit reached.");
        limited.retry_after = Some(Duration::from_secs(3 * 3600 + 300));
        let provider = ScriptedProvider::new(vec![Script::SendFails(limited), good_reply()]);

        let seen = collect(provider.clone(), fast_policy(3)).await;
        assert_eq!(provider.calls(), 1);
        assert_eq!(
            seen.error.expect("error surfaces").to_string(),
            "Usage limit reached. The provider asked to wait 3h 5m before trying again"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn an_explicit_limit_retries_after_the_capped_wait() {
        for hint in [60, 3600] {
            let mut limited = ProviderError::new(ProviderErrorKind::RateLimited, "rate limited");
            limited.retry_after = Some(Duration::from_secs(hint));
            let provider = ScriptedProvider::new(vec![Script::SendFails(limited), good_reply()]);
            let retrying = RetryingProvider::new(provider.clone(), RetryPolicy::new(1));
            let mut req = request();
            req.transport.max_retry_delay_secs = Some(15);
            let mut stream = retrying.send(req).await.unwrap();
            assert!(
                matches!(stream.next().await, Some(Ok(ProviderEvent::Retry { delay, .. })) if delay == Duration::from_secs(15))
            );
            tokio::time::advance(Duration::from_secs(14)).await;
            assert_eq!(provider.calls(), 1);
            while let Some(item) = stream.next().await {
                item.unwrap();
            }
            assert_eq!(provider.calls(), 2);
        }
    }

    #[test]
    fn the_configured_cap_bounds_backoff_and_zero_disables_retries() {
        let mut policy = RetryPolicy::new(12);
        policy.delay_cap = Some(Duration::from_secs(15));
        assert_eq!(policy.delay_for(&overloaded(), 9), policy.delay_cap);
        assert_eq!(policy.delay_for(&overloaded(), 12), None);
        policy.delay_cap = Some(Duration::ZERO);
        assert_eq!(policy.delay_for(&overloaded(), 0), None);
    }

    /// A failure that is not worth retrying still tells the user how long
    /// the provider wants them to wait.
    #[tokio::test]
    async fn fatal_failure_with_a_reset_time_names_the_wait() {
        let mut spent = ProviderError::new(
            ProviderErrorKind::Fatal,
            "OpenAI usage limit reached (HTTP 429): The usage limit has been reached",
        );
        spent.retry_after = Some(Duration::from_secs(11_100));
        let provider = ScriptedProvider::new(vec![Script::SendFails(spent), good_reply()]);
        let seen = collect(provider.clone(), fast_policy(3)).await;
        assert_eq!(provider.calls(), 1);
        assert_eq!(
            seen.error.expect("error surfaces").to_string(),
            "OpenAI usage limit reached (HTTP 429): The usage limit has been reached. \
             The provider asked to wait 3h 5m before trying again"
        );
    }

    #[test]
    fn backoff_doubles_up_to_the_cap_with_bounded_jitter() {
        let policy = RetryPolicy {
            max_retries: 10,
            base_delay: Duration::from_millis(100),
            max_delay: Duration::from_millis(1000),
            max_retry_after: Duration::from_secs(60),
            delay_cap: None,
        };
        for (retries_done, nominal_ms) in
            [(0, 100), (1, 200), (2, 400), (3, 800), (4, 1000), (9, 1000)]
        {
            for _ in 0..50 {
                let delay = policy.backoff(retries_done).as_secs_f64() * 1000.0;
                let nominal = nominal_ms as f64;
                assert!(
                    delay >= nominal * 0.75 - 0.001 && delay <= nominal + 0.001,
                    "retry {retries_done}: {delay}ms outside [{}, {nominal}]",
                    nominal * 0.75
                );
            }
        }
    }

    #[test]
    fn short_retry_hints_cannot_bypass_backoff() {
        let policy = RetryPolicy::new(25);
        for hint in [Duration::ZERO, Duration::from_millis(20)] {
            let mut limited = ProviderError::new(ProviderErrorKind::RateLimited, "slow down");
            limited.retry_after = Some(hint);
            for (attempt, floor_ms) in [(0, 750), (1, 1500), (2, 3000), (19, 22500)] {
                assert!(
                    policy.delay_for(&limited, attempt).unwrap() >= Duration::from_millis(floor_ms)
                );
            }
        }
    }

    #[test]
    fn delay_for_respects_kind_budget_and_retry_after() {
        let policy = RetryPolicy::new(2);
        let transient = overloaded();
        assert!(policy.delay_for(&transient, 0).is_some());
        assert!(policy.delay_for(&transient, 1).is_some());
        assert!(policy.delay_for(&transient, 2).is_none(), "budget spent");

        let fatal = ProviderError::new(ProviderErrorKind::Fatal, "no");
        assert!(policy.delay_for(&fatal, 0).is_none());

        let mut limited = ProviderError::new(ProviderErrorKind::RateLimited, "wait");
        limited.retry_after = Some(Duration::from_secs(20));
        assert_eq!(policy.delay_for(&limited, 0), Some(Duration::from_secs(20)));
        limited.retry_after = Some(Duration::from_secs(61));
        assert_eq!(policy.delay_for(&limited, 0), None);
    }

    /// Dropping the stream (a cancelled turn) must end a backoff wait and
    /// release the inner request instead of leaving a task asleep or a
    /// connection open.
    #[tokio::test]
    async fn dropping_the_stream_stops_the_backoff_and_the_inner_request() {
        // Long backoff: only a prompt reaction to the drop can end the test.
        let slow = RetryPolicy {
            max_retries: 3,
            base_delay: Duration::from_secs(600),
            max_delay: Duration::from_secs(600),
            max_retry_after: Duration::from_secs(600),
            delay_cap: None,
        };
        let provider = ScriptedProvider::new(vec![Script::SendFails(overloaded())]);
        let retrying = RetryingProvider::new(provider.clone(), slow);
        let mut stream = retrying.send(request()).await.unwrap();
        // Wait for the retry notice: the driver is now in its backoff sleep.
        let first = stream.next().await.expect("retry notice").expect("ok");
        assert!(matches!(first, ProviderEvent::Retry { .. }));
        drop(stream);
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(provider.calls(), 1, "no retry may start after the drop");

        // Same for an attempt that is hanging on the provider.
        let provider = ScriptedProvider::new(vec![Script::Hang]);
        let retrying = RetryingProvider::new(provider.clone(), fast_policy(3));
        let stream = retrying.send(request()).await.unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(provider.calls(), 1);
        drop(stream);
        let inner_tx = provider.take_hung().expect("the attempt is hanging");
        tokio::time::timeout(Duration::from_secs(5), inner_tx.closed())
            .await
            .expect("the inner stream must be dropped once nobody listens");
    }

    #[test]
    fn waits_are_formatted_for_people() {
        assert_eq!(format_wait(Duration::from_millis(250)), "250ms");
        assert_eq!(format_wait(Duration::from_secs(4)), "4s");
        assert_eq!(format_wait(Duration::from_millis(1500)), "2s");
        assert_eq!(format_wait(Duration::from_secs(90)), "2m");
        assert_eq!(format_wait(Duration::from_secs(3 * 3600 + 300)), "3h 5m");
        assert_eq!(format_wait(Duration::from_secs(7200)), "2h");
    }
}
